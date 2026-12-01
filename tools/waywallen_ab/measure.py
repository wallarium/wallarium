import argparse
import collections
import hashlib
import json
import math
import os
from pathlib import Path
import re
import statistics
import subprocess
import time

TEMP = Path("/tmp/ww-compare-perf")
HOME = Path.home()
STEAM = HOME / ".local/share/Steam/steamapps"
ASSETS = STEAM / "common/wallpaper_engine/assets"
RUST_BIN = Path(__file__).resolve().parents[2] / "target/release"
OWE = Path("/tmp/ww-compare-owe/src/build/release/bin/owe-sceneviewer/SceneViewer")
DRM_LABEL = re.compile(r"^(drm-engine-[^:]+):\s+(\d+) ns$", re.M)
DRM_MEMORY = re.compile(r"^(drm-(?:total|resident)-[^:]+):[ \t]+(\d+)(?:[ \t]+(B|KiB|MiB|GiB|TiB))?$", re.M)
DRM_MEMORY_TO_KIB = {"": 1 / 1024, "B": 1 / 1024, "KiB": 1,
                     "MiB": 1024, "GiB": 1024**2, "TiB": 1024**3}
WL_LINE = re.compile(r"\[\s*((?:\d\d:){0,2}\d+\.\d+)\].*?->\s+wl_surface(?:@|#)(\d+)\.(attach|commit)\((.*)\)")
HZ = os.sysconf("SC_CLK_TCK")


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def wait_until(deadline):
    time.sleep(max(0, deadline - time.monotonic()))


def start_sway(out):
    runtime = TEMP / "runtime"
    runtime.mkdir(exist_ok=True, mode=0o700)
    env = dict(os.environ)
    for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK", "XDG_SESSION_TYPE",
                "WAYLAND_DEBUG", "WLR_BACKENDS", "WLR_RENDERER", "WLR_DRM_DEVICES"):
        env.pop(key, None)
    env.update(XDG_RUNTIME_DIR=str(runtime), WLR_BACKENDS="headless",
               WLR_HEADLESS_OUTPUTS="1", WLR_RENDERER="gles2",
               WLR_RENDER_DRM_DEVICE="/dev/dri/renderD128")
    with (out / "sway.log").open("wb") as log:
        sway = subprocess.Popen(["sway", "-c", TEMP / "sway.conf", "--verbose"], env=env,
                                stdout=log, stderr=log)
    try:
        end = time.monotonic() + 8
        while time.monotonic() < end and sway.poll() is None:
            sockets = [p for p in runtime.glob("wayland-*") if p.is_socket()]
            sway_socket = runtime / f"sway-ipc.{os.getuid()}.{sway.pid}.sock"
            if sockets and sway_socket.is_socket():
                env.update(WAYLAND_DISPLAY=sockets[0].name, SWAYSOCK=str(sway_socket),
                           XDG_SESSION_TYPE="wayland")
                return sway, env
            time.sleep(0.1)
        raise RuntimeError("isolated Sway did not start; see sway.log")
    except BaseException:
        stop(sway)
        raise


def read_drm_memory(infos):
    clients = {}
    for info in infos:
        match = re.search(r"^drm-client-id:\s+(\d+)", info, re.M)
        if not match:
            continue
        counters = {name: int(value) * DRM_MEMORY_TO_KIB[unit]
                    for name, value, unit in DRM_MEMORY.findall(info)}
        if counters:
            # Client numbers are local to a DRM device.
            device = re.search(r"^drm-pdev:\s*(\S+)", info, re.M)
            client = f"{device[1] if device else ''}:{match[1]}"
            accumulate_drm_memory(clients, {client: counters})
    return clients


def accumulate_drm_memory(clients, observation):
    for client, counters in observation.items():
        merged = clients.setdefault(client, {})
        for name, value in counters.items():
            merged[name] = max(value, merged.get(name, 0))


def observe(pid, full=False, gpu_memory=False):
    proc = Path("/proc") / str(pid)
    stat = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    try:
        mem = (proc / "smaps_rollup").read_text()
    except PermissionError:
        mem = ""
    rss = re.search(r"^Rss:\s+(\d+) kB", mem, re.M)
    pss = re.search(r"^Pss:\s+(\d+) kB", mem, re.M)
    sample = {"cpu_s": (int(stat[11]) + int(stat[12])) / HZ,
              "rss_kib": int(rss[1]) if rss else None,
              "pss_kib": int(pss[1]) if pss else None, "gpu": {}}
    children = set()
    for thread in (proc / "task").iterdir():
        try:
            children.update(int(x) for x in (thread / "children").read_text().split())
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            pass
    sample["children"] = sorted(children)
    
    if full or gpu_memory:
        infos = []
        for fd in (proc / "fdinfo").iterdir():
            try:
                info = fd.read_text()
            except (FileNotFoundError, PermissionError):
                continue
            match = re.search(r"^drm-client-id:\s+(\d+)", info, re.M)
            if match:
                infos.append(info)
                if full:
                    for name, value in DRM_LABEL.findall(info):
                        row = sample["gpu"].setdefault(match[1], {})
                        row[name] = max(int(value), row.get(name, 0))
        if full:
            sample["fdinfo"] = infos
        if gpu_memory:
            sample["gpu_memory_kib"] = read_drm_memory(infos)
    return sample


def summarize(samples, elapsed):
    first, last = samples[0], samples[-1]
    engines = collections.Counter()
    for client in first["gpu"].keys() & last["gpu"].keys():
        for engine in first["gpu"][client].keys() & last["gpu"][client].keys():
            delta = last["gpu"][client][engine] - first["gpu"][client][engine]
            if delta >= 0:
                engines[engine] += delta
    def median_mib(key):
        values = [x[key] for x in samples if x[key] is not None]
        return statistics.median(values) / 1024 if values else None

    return {
        "cpu_pct_one_core": (last["cpu_s"] - first["cpu_s"]) / elapsed * 100,
        "median_rss_mib": median_mib("rss_kib"),
        "median_pss_mib": median_mib("pss_kib"),
        "gpu_engine_busy_pct": {k: v / 1e9 / elapsed * 100 for k, v in engines.items()},
    }


def cadence(log, start, end, elapsed):
    times = collections.defaultdict(list)
    attaches = set()
    with log.open("rb") as stream:
        stream.seek(start)
        for line in stream.read(end - start).decode(errors="replace").splitlines():
            match = WL_LINE.search(line)
            if not match:
                continue
            stamp, surface, op, arg = match.groups()
            if op == "attach" and "wl_buffer" in arg:
                attaches.add(surface)
            elif op == "commit" and surface in attaches:
                attaches.remove(surface)
                pieces = stamp.split(":")
                if len(pieces) == 3:
                    hours, minutes, seconds = map(float, pieces)
                    raw = (hours * 3600 + minutes * 60 + seconds) * 1000
                    wrap = 86400000
                else:
                    raw = float(stamp)
                    wrap = 4294967.296
                prev = times[surface][-1] if times[surface] else raw
                raw += round((prev - raw) / wrap) * wrap
                times[surface].append(raw)
    if not times:
        return {}
    surface = max(times, key=lambda k: len(times[k]))
    timestamps = times[surface]
    gaps = sorted(y - x for x, y in zip(timestamps, timestamps[1:]))
    return {"surface": surface, "buffer_commits_by_surface": {k: len(v) for k, v in times.items()},
            "fps_buffer_commits": len(timestamps) / elapsed,
            "gap_median_ms": statistics.median(gaps) if gaps else None,
            "gap_p95_ms": gaps[math.ceil(len(gaps) * .95) - 1] if gaps else None}


def run(out, args, sway, env, name, n):
    prefix = out / f"{n:02}-{name}"
    project = STEAM / "workshop/content/431960" / args.scene
    if name == "rust":
        duration = str(math.ceil(args.warmup + args.measure + 5))
        command = [RUST_BIN / "wallarium", "preview", project, "--assets", ASSETS,
                   "--size", "1920x1080", "--fps", str(args.fps), "--duration", duration,
                   "--presentation-mode", "fixed", "--mute", "--shader-worker",
                   RUST_BIN / "wlr-shader-worker", "--script-worker", RUST_BIN / "wlr-script-worker"]
    else:
        command = [args.owe, "-R", "1920x1080", "-f", str(args.fps), "-M", "1",
                   "-C", TEMP / "owe-shader-cache", ASSETS, project / "scene.pkg"]
    app_env = dict(env, WAYLAND_DEBUG="client", VK_DRIVER_FILES="/usr/share/vulkan/icd.d/intel_icd.json",
                   MESA_SHADER_CACHE_DIR=str(TEMP / "mesa-cache"), PULSE_SERVER="unix:/tmp/ww-compare-perf/no-pulse")
    for key in ("WP_HEADLESS", "WP_COMPILE_ONLY", "RUST_LOG"):
        app_env.pop(key, None)
    log_path = prefix.with_suffix(".log")
    with log_path.open("wb") as log:
        app = subprocess.Popen(command, stdout=log, stderr=log, stdin=subprocess.DEVNULL, env=app_env)
    try:
        start = time.monotonic()
        if args.screenshots:
            for idx, fraction in enumerate((.42, .78), 1):
                wait_until(start + args.warmup * fraction)
                subprocess.run(["grim", "-o", "HEADLESS-1", f"{prefix}-frame-{idx}.png"],
                               env=env, timeout=5, check=True)
            tree = subprocess.check_output(["swaymsg", "-t", "get_tree", "-r"], env=env)
            prefix.with_suffix(".sway-tree.json").write_bytes(tree)
        wait_until(start + args.warmup)
        app_samples = []
        sway_samples = []
        offsets = []
        bounds = []
        for second in range(args.measure + 1):
            wait_until(start + args.warmup + second)
            if app.poll() is not None:
                raise RuntimeError(f"{name} exited early, rc={app.returncode}. See {log_path}")
            endpoint = second in (0, args.measure)
            if endpoint:
                offsets.append(log_path.stat().st_size)
                bounds.append(time.monotonic())
            app_sample = observe(app.pid, endpoint)
            app_sample["workers"] = {}
            for child_pid in app_sample["children"]:
                try:
                    child = observe(child_pid, endpoint)
                    worker_name = (Path("/proc") / str(child_pid) / "comm").read_text().strip()
                    child["name"] = worker_name
                    app_sample["workers"][str(child_pid)] = child
                except (FileNotFoundError, ProcessLookupError):
                    pass
            app_samples.append(app_sample)
            sway_samples.append(observe(sway.pid))
        elapsed = bounds[-1] - bounds[0]
        result = {
            "instance": n, "player": name, "scene": args.scene, "target_fps": args.fps,
            "warmup_s": args.warmup, "measure_s": elapsed, "command": [str(x) for x in command],
            "player_metrics": summarize(app_samples, elapsed),
            "sway_metrics": summarize(sway_samples, elapsed),
            "worker_metrics": {
                f'{entry["name"]}:{child}': summarize(
                    [x["workers"][child] for x in app_samples if child in x["workers"]], elapsed)
                for child, entry in app_samples[0]["workers"].items()
                if child in app_samples[-1]["workers"]
            },
            "cadence": cadence(log_path, *offsets, elapsed),
        }
        prefix.with_suffix(".json").write_text(json.dumps(
            dict(result, raw_player=app_samples, raw_sway=sway_samples), indent=2))
        print(json.dumps(result), flush=True)
    finally:
        stop(app)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--owe", type=Path, default=OWE)
    parser.add_argument("--scene", default="2282120494")
    parser.add_argument("--fps", type=int, default=30)
    parser.add_argument("--warmup", type=int, default=30)
    parser.add_argument("--measure", type=int, default=120)
    parser.add_argument("--screenshots", action="store_true")
    parser.add_argument("order", nargs="+", choices=("rust", "owe"))
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    sway, env = start_sway(args.out)
    try:
        outputs = subprocess.check_output(["swaymsg", "-t", "get_outputs", "-r"], env=env)
        args.out.joinpath("outputs.json").write_bytes(outputs)
        for n, name in enumerate(args.order, 1):
            run(args.out, args, sway, env, name, n)
    finally:
        stop(sway)


if __name__ == "__main__":
    main()
