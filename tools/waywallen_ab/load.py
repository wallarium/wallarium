#!/usr/bin/python3
"""Nightly Rust / Waywallen 0.6.1 A/B on the two physical niri outputs."""

import argparse
from contextlib import nullcontext
from dataclasses import dataclass
from fractions import Fraction
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import signal
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
from uuid import uuid4

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import live
import run as rust_ab
from measure import RUST_BIN
from run import ASSETS, OUTPUTS, SERVICE, WORKSHOP, focus, niri, niri_pid, visibility
from ww import audio, profile
from ww.process import CleanupError, Interrupted, Scopes, defer_interrupts, interrupted, userctl

CEF = Path.home() / ".local/share/wallarium/runtime/cef135-135.0.17"
WAYWALLEN = Path.home() / ".local/opt/waywallen/squashfs-root/AppRun"
DEFAULT_IDS = "1888636115,2282120494,2142532648,2866203962,3393721801,2068918000,1214148605,2239404078,1087188303"
ORDER = {"A1": "rust", "B1": "ww", "B2": "ww", "A2": "rust"}
NAMESPACES = {"rust": "wallarium", "ww": "waywallen"}
BUFFER_ATTACH = re.compile(r"->\s+wl_surface[#@]\d+\.attach\((?:wl_buffer[#@]|object#)")
RESERVE = 10
READY_TIMEOUT = 30
LEGACY = {
    "1888636115": ("Abstract Landscape", "scene", "mirror", 30),
    "2239404078": ("black_clock", "web", "background", 30),
    "1214148605": ("Animated Forest Snow 4K", "video", "mirror", 30.03),
}


def trace_module(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), HERE / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


CADENCE = trace_module("live-cadence")
PRESENTATION = trace_module("presentation-summary")


def checkout():
    return Path(subprocess.check_output(
        ["git", "-C", HERE, "rev-parse", "--path-format=absolute", "--git-common-dir"],
        text=True, timeout=5,
    ).strip()).resolve().parent


def save(path, data):
    encoded = json.dumps(data, ensure_ascii=False, indent=2) + "\n"
    with defer_interrupts():
        path.write_text(encoded, encoding="utf-8")


def verify_executable(path):
    if not path.is_file() or not os.access(path, os.X_OK):
        raise RuntimeError(f"missing executable: {path}")


def video_fps(path):
    ffprobe = shutil.which("ffprobe")
    if ffprobe:
        try:
            result = subprocess.check_output(
                [ffprobe, "-v", "error", "-select_streams", "v:0", "-show_entries",
                 "stream=avg_frame_rate,r_frame_rate", "-of", "json", path],
                stderr=subprocess.DEVNULL, timeout=10,
            )
            stream = json.loads(result)["streams"][0]
            for key in ("avg_frame_rate", "r_frame_rate"):
                try:
                    rate = Fraction(stream.get(key, "0"))
                except (ValueError, ZeroDivisionError):
                    continue
                if rate > 0:
                    return float(min(rate, 60)), f"ffprobe:{key}"
        except (OSError, subprocess.SubprocessError, ValueError, KeyError, IndexError):
            pass
    return 30, "fallback"


@dataclass(frozen=True)
class Wallpaper:
    project: Path
    meta: dict

    @classmethod
    def read(cls, ident, args):
        project = WORKSHOP / ident
        manifest = project / "project.json"
        if not manifest.is_file():
            raise RuntimeError(f"missing Workshop project: {manifest}")
        data = json.loads(manifest.read_text(encoding="utf-8-sig"))
        kind = str(data.get("type", "")).lower()
        if kind not in ("scene", "web", "video"):
            raise RuntimeError(f"{ident}: unsupported project type {kind!r}")
        warmup, window = (args.web_warmup, args.web_measure) if kind == "web" else (args.warmup, args.measure)
        if args.smoke:
            warmup, window = 2, 5
        rust_mode = args.rust_mode if "rust" in args.sides else None
        if rust_mode == "mirror" and kind == "web":
            raise RuntimeError(f"{ident}: train I mirror-background supports Scene and Video; use background for Web")
        limit = 20 if rust_mode == "mirror" else 3600
        if rust_mode and warmup + window + RESERVE > limit:
            raise RuntimeError(f"{ident}: {rust_mode} needs warmup + measure + {RESERVE}s to fit in {limit}s")
        target, rate_source = 30, "configured"
        if kind == "video":
            media = (project / data.get("file", "")).resolve()
            if not media.is_relative_to(project.resolve()) or not media.is_file():
                raise RuntimeError(f"{ident}: missing or external video file: {media}")
            target, rate_source = video_fps(media)
        return cls(project, {
            "id": ident, "title": data.get("title") or ident, "type": kind,
            "rust_mode": rust_mode, "ww_mode": "layer-shell" if "ww" in args.sides else None,
            "warmup_s": warmup, "measure_s": window, "target_fps": target, "fps_source": rate_source,
            "audio": args.audio, "outputs": list(OUTPUTS),
            "service_running": SERVICE_RUNNING_OK,
        })


SERVICE_RUNNING_OK = False


def connected_outputs():
    """Outputs niri currently shows (logical geometry present), not a fixed pair."""
    names = tuple(sorted(name for name, output in niri("outputs").items() if output.get("logical")))
    if not names:
        raise RuntimeError("niri reports no connected outputs")
    return names


def use_outputs(names):
    # run.visibility() filters by run.OUTPUTS, so both modules follow the live set.
    global OUTPUTS
    OUTPUTS = tuple(names)
    rust_ab.OUTPUTS = OUTPUTS


def background_layers(layers, namespace):
    return [entry["output"] for entry in layers
            if entry["layer"] == "Background" and entry["output"] in OUTPUTS
            and namespace in entry["namespace"].lower()
            # I.2 adds a transparent input surface (`<namespace>-input`) per output.
            and not entry["namespace"].lower().endswith("-input")]


def require_clear_background():
    state = userctl("is-active", SERVICE)
    if SERVICE_RUNNING_OK:
        # Only for --sides ww smoke/runs: the service keeps its own layers; ours are told apart by namespace.
        pass
    elif (state.returncode, state.stdout.strip()) not in {(3, "inactive"), (3, "failed"), (4, "unknown")}:
        raise RuntimeError(f"{SERVICE}: expected an inactive service, got "
                           f"{state.stdout.strip() or state.stderr.strip() or state.returncode}")
    layers = niri("layers")
    for side, namespace in NAMESPACES.items():
        if SERVICE_RUNNING_OK and side == "rust":
            continue
        occupied = background_layers(layers, namespace)
        if occupied:
            raise RuntimeError(f"background layers with namespace {namespace!r} on {', '.join(sorted(occupied))}")


def preflight(args, wallpapers, main_dir):
    if not (args.smoke or args.no_pause_check or (main_dir / "artifacts/PAUSE-HEAVY").is_file()):
        raise RuntimeError(f"missing {main_dir / 'artifacts/PAUSE-HEAVY'}")
    binaries = {"systemctl", "systemd-run", "niri"}
    if "rust" in args.sides:
        engines = ["wallarium"]
        if any(wall.meta["type"] == "scene" for wall in wallpapers):
            engines += ["wlr-shader-worker", "wlr-script-worker"]
        if any(wall.meta["type"] == "web" for wall in wallpapers):
            engines.append("wlr-cef-helper")
            if not args.cef_runtime.is_dir():
                raise RuntimeError(f"missing CEF runtime: {args.cef_runtime}")
        for engine in engines:
            verify_executable(args.bin_dir / engine)
    if "ww" in args.sides:
        verify_executable(args.waywallen)
        if not profile.PLUGIN_SOURCE.is_dir():
            raise RuntimeError(f"missing Waywallen Workshop plugin: {profile.PLUGIN_SOURCE}")
        binaries.add("dbus-run-session")
    if not ASSETS.is_dir():
        raise RuntimeError(f"missing Wallpaper Engine assets: {ASSETS}")
    if not args.smoke:
        binaries.add("grim")
    if args.audio == "null":
        binaries.update(audio.dependencies())
    for binary in sorted(binaries):
        if not shutil.which(binary):
            raise RuntimeError(f"missing command: {binary}")
    display = Path(os.environ["WAYLAND_DISPLAY"])
    host_runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    wayland = (host_runtime / display).absolute()
    if not wayland.is_socket():
        raise RuntimeError(f"missing Wayland socket: {wayland}")
    os.environ.setdefault("DBUS_SESSION_BUS_ADDRESS", f"unix:path={host_runtime / 'bus'}")
    require_clear_background()
    active = visibility()["active_workspace_ids"]
    if set(active) != set(OUTPUTS):
        raise RuntimeError(f"active workspaces required on every connected output: {', '.join(OUTPUTS)}")
    if "ww" in args.sides:
        extra = {w["output"] for w in niri("workspaces") if w["is_active"] and w["output"] not in OUTPUTS}
        if extra:
            raise RuntimeError(f"Waywallen restores globally; additional active outputs: {extra}")
    return wayland, niri_pid()


def action(*args):
    subprocess.run(["niri", "msg", "action", *args], check=True, timeout=5)


def require_visible(expected):
    state = visibility()
    if state["visible_window_ids"] or state["overview"] or state["active_workspace_ids"] != expected:
        raise RuntimeError("expected empty, unchanged active workspaces with overview closed")
    return state


class Desktop:
    def __init__(self, switch, smoke):
        self.switch = switch
        self.smoke = smoke
        self.saved = None
        self.expected = None

    def prepare(self):
        if self.smoke and not self.switch:
            return
        if not self.switch:
            expected = visibility()["active_workspace_ids"]
            require_visible(expected)
            self.expected = expected
            return
        workspaces = niri("workspaces")
        windows = niri("windows")
        active = {w["output"]: w["id"] for w in workspaces if w["is_active"] and w["output"] in OUTPUTS}
        focused = next(w["output"] for w in workspaces if w["is_focused"])
        window = next((w["id"] for w in windows if w["is_focused"]), None)
        overview = niri("overview-state")["is_open"]
        occupied = {w["workspace_id"] for w in windows}
        selected = {}
        for output in OUTPUTS:
            targets = [w for w in workspaces if w["output"] == output and w["id"] not in occupied]
            if not targets:
                raise RuntimeError(f"no existing empty workspace on {output}")
            selected[output] = max(targets, key=lambda w: w["is_active"])["id"]
        self.saved = (active, focused, window, overview)
        if overview:
            action("close-overview")
        for output, ident in selected.items():
            if ident != active[output]:
                focus(output, ident)
        action("focus-monitor", focused)
        require_visible(selected)
        self.expected = selected

    def proof(self, folder, label):
        if self.smoke:
            return
        save(folder / f"{label}-visibility.json", visibility())
        require_visible(self.expected)
        frames = {output: subprocess.check_output(["grim", "-s", ".25", "-o", output, "-"], timeout=5)
                  for output in OUTPUTS}
        require_visible(self.expected)
        for output, png in frames.items():
            (folder / f"{label}-{output}.png").write_bytes(png)

    def restore(self):
        if self.saved is None:
            return
        active, focused, window, overview = self.saved
        errors = []
        work = [(focus, (output, ident)) for output, ident in active.items()]
        work.append((action, ("focus-monitor", focused)))
        if window is not None:
            work.append((action, ("focus-window", "--id", str(window))))
        if overview:
            work.append((action, ("open-overview",)))
        for restore, args in work:
            try:
                restore(*args)
            except (OSError, subprocess.SubprocessError, RuntimeError, StopIteration) as error:
                errors.append(str(error) or repr(error))
        if errors:
            raise CleanupError("desktop restoration: " + ", ".join(errors))


def rust_commands(args, wallpaper, sink):
    meta = wallpaper.meta
    kind = meta["type"]
    fps = "60" if kind == "video" else "30"
    mode = "fixed" if kind == "scene" else "source"
    duration = meta["warmup_s"] + meta["measure_s"] + RESERVE
    common = [wallpaper.project, "--duration", str(duration), "--presentation-mode", mode]
    if kind != "web":
        common += ["--assets", ASSETS]
    if kind == "scene":
        common += ["--shader-worker", args.bin_dir / "wlr-shader-worker",
                   "--script-worker", args.bin_dir / "wlr-script-worker", "--mute"]
    elif kind == "web":
        common += ["--web-helper", args.bin_dir / "wlr-cef-helper", "--web-runtime", args.cef_runtime, "--mute"]
    elif sink:
        common += ["--audio-volume", "30", "--audio-sink", sink]
    else:
        common.append("--mute")
    exe = args.bin_dir / "wallarium"
    if meta["rust_mode"] == "mirror":
        screens = [arg for output in OUTPUTS for arg in ("--screen", f"{output}@{fps}")]
        return {"mirror": [exe, "mirror-background", *common, *screens]}
    return {output: [exe, "background", *common, "--monitor", output, "--fps", fps] for output in OUTPUTS}


def own_layers_ready(layers, side):
    other = "ww" if side == "rust" else "rust"
    competing = background_layers(layers, NAMESPACES[other])
    if SERVICE_RUNNING_OK and other == "rust":
        competing = []
    return sorted(background_layers(layers, NAMESPACES[side])) == sorted(OUTPUTS) and not competing


def await_layers(scopes, side, traces):
    deadline = time.monotonic() + READY_TIMEOUT
    while time.monotonic() < deadline:
        scopes.alive()
        layers = niri("layers")
        if own_layers_ready(layers, side):
            contents = [trace.read_text(errors="replace") for trace in traces]
            names = "".join(contents)
            if all(output in names for output in OUTPUTS) and all(BUFFER_ATTACH.search(log) for log in contents):
                return layers
        time.sleep(.2)
    raise RuntimeError(f"{side} did not map both background layers within {READY_TIMEOUT}s")


def wait_for_browser_scopes(scopes, groups):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        scopes.alive()
        if len(scopes.record_browsers(groups)) == 2:
            return
        time.sleep(.2)
    raise RuntimeError("expected two dedicated Rust browser scopes")


def isolated(base, root, wayland):
    env = audio.silent_environment(base, root)
    runtime = root / "runtime"
    runtime.mkdir(mode=0o700)
    # The engine's CEF helpers start their own `systemd-run --user` scopes; systemd 257+
    # reaches the user manager through $XDG_RUNTIME_DIR/systemd/private. Expose only that
    # (and the session bus socket), not the rest of the host runtime dir.
    host = Path(os.environ["XDG_RUNTIME_DIR"])
    for name in ("systemd", "bus"):
        if (host / name).exists():
            (runtime / name).symlink_to(host / name)
    env.update(XDG_RUNTIME_DIR=str(runtime), WAYLAND_DISPLAY=str(wayland),
               XDG_SESSION_TYPE="wayland", WAYLAND_DEBUG="client")
    for key in ("DISPLAY", "WAYLAND_SOCKET", "NIRI_SOCKET", "SWAYSOCK"):
        env.pop(key, None)
    return env


def prepare_ww(args, root, wayland, wallpapers, prefix):
    profile_root = root / "waywallen"
    ww = profile.Profile(profile_root, wayland)
    ww.stage((wall.project for wall in wallpapers), ASSETS)
    env = ww.environment(audio.silent_environment(os.environ, root))
    launch = profile.command(args.waywallen, preparation=True)
    with Scopes(f"{prefix}-ww-init") as scopes:
        scopes.launch("db", launch, env, args.out / "ww-init.log", 40)
        plugin = ww.wait_for_plugin(scopes.alive)
    ww.register_library(plugin)
    expected = {wall.meta["id"]: wall.meta["type"] for wall in wallpapers}
    with Scopes(f"{prefix}-ww-scan") as scopes:
        scopes.launch("db", launch, env, args.out / "ww-scan.log", 70)
        errors = ww.scan(expected, scopes.alive)
    return ww, errors


def run_tag(args, desktop, ww, wallpaper, tag, out, tmp, wayland, npid, prefix):
    meta = wallpaper.meta
    side = ORDER[tag]
    tag_name = f"{prefix}-{meta['id']}-{tag.lower()}"
    root = Path(tempfile.mkdtemp(prefix=f"{tag.lower()}-", dir=tmp))
    env = isolated(os.environ, root, wayland)
    use_audio = args.audio == "null" and meta["type"] == "video"
    raw_path = out / f"{tag}.json"
    audio_scope = (audio.NullAudio(root, tag_name, env, out / f"{tag}-audio.log").running()
                   if args.audio == "null" else nullcontext())
    browser_count = 2 if side == "rust" and meta["type"] == "web" else None
    with audio_scope as sound, Scopes(tag_name, track_browsers=bool(browser_count)) as scopes:
        if sound:
            env = sound.env
        if side == "rust":
            commands = rust_commands(args, wallpaper, sound.sink if use_audio else None)
        else:
            item_id, item_path = ww.items[meta["id"]]
            ww.configure(item_id, meta["type"], use_audio)
            env = ww.environment(env)
            commands = {"ww": profile.command(args.waywallen)}
        traces = []
        units = []
        duration = meta["warmup_s"] + meta["measure_s"]
        for output, argv in commands.items():
            suffix = "" if output in ("ww", "mirror") else "-" + output
            trace = out / f"{tag}{suffix}-wayland.log"
            units.append(scopes.launch(output.lower(), argv, env, trace, READY_TIMEOUT + duration + 35))
            traces.append(trace)
        save(out / f"{tag}-layers-ready.json", await_layers(scopes, side, traces))
        groups = [live.scope_group(unit) for unit in units]
        if browser_count:
            wait_for_browser_scopes(scopes, groups)
        initial_streams = sound.verify() if sound else None
        desktop.proof(out, f"{tag}-before")

        def check_members(_pids, browsers):
            scopes.browsers.update(path.name for path in browsers)

        options = argparse.Namespace(
            unit=units[0], pid=[], niri=npid, warmup=meta["warmup_s"], measure=meta["measure_s"],
            rust_status=False, trace=traces, skip_desktop=True, visibility=not args.smoke,
            expect_browser_scopes=browser_count, gpu_memory=True,
        )
        result = live.sample(options, groups, check=scopes.alive, on_members=check_members)
        result["units"] = units
        if side == "ww":
            result["ww_item"] = {"id": item_id, "external_id": meta["id"], "path": item_path}
        save(raw_path, result)
        if sound:
            result["null_audio"] = {"sink": sound.sink, "pids_before": initial_streams, "pids_after": sound.verify()}
            save(raw_path, result)
        scopes.alive()
        layers = niri("layers")
        save(out / f"{tag}-layers-ended.json", layers)
        if not own_layers_ready(layers, side):
            raise RuntimeError(f"{side}: expected one background layer per output and no competing layer")
        if browser_count and not result["summary"]["browser_scope_complete"]:
            raise RuntimeError("Rust browser scopes changed during the measurement")
        if not args.smoke:
            if any(any(point.get(output) != {"workspace_id": ident, "active_window_id": None}
                       for output, ident in desktop.expected.items())
                   for point in result["visibility_by_second"]):
                raise RuntimeError("visible workspace or window changed during the measurement")
        desktop.proof(out, f"{tag}-after")
    return result


def trace_metrics(raw, raw_path, side, fps):
    elapsed = raw.get("elapsed_s")
    if not elapsed or elapsed <= 0:
        return {}, []
    cadence = {}
    notes = []
    presented = {}
    for trace in raw.get("wayland_traces") or [raw.get("wayland_trace")]:
        if not trace or not trace.get("path") or not trace.get("offsets"):
            continue
        path = Path(trace["path"])
        if not path.is_absolute() or not path.is_file():
            path = raw_path.parent / path.name
        if not path.is_file():
            notes.append(f"Файл трассы отсутствует: {path.name}")
            continue
        marks = trace["offsets"]
        if len(marks) != 2 or not 0 <= marks[0] < marks[1] <= path.stat().st_size:
            notes.append(f"Границы окна трассы недоступны: {path.name}")
            continue
        try:
            counts, ambiguous = CADENCE.output_cadence(path, marks, elapsed, fps, side == "ww")
            events = (PRESENTATION.presented_timestamps(CADENCE.trace_lines(path, marks))
                      if side == "rust" else {})
        except (OSError, ValueError) as error:
            notes.append(f"Трасса {path.name}: {error}")
            continue
        cadence.update({output: {"interval_source": "commit" if side == "ww" else "presented", **metrics}
                        for output, metrics in counts.items()})
        if ambiguous:
            notes.append("Совпали ID поверхностей в общей трассе: " + ", ".join(ambiguous))
        for output, stamps in events.items():
            presented.setdefault(output, []).extend(stamps)
    for output, stamps in presented.items():
        cadence.setdefault(output, {"interval_source": "presented"}).update(
            presented_per_second=len(stamps) / elapsed,
            **CADENCE.interval_stats(sorted(stamps), fps),
        )
    return cadence, notes


def row_from_raw(meta, tag, raw, path):
    side = ORDER[tag]
    summary = raw.get("summary", {})
    player = summary.get("player", {})
    compositor = summary.get("niri", {})
    gpu = player.get("gpu_engine_busy_pct", {})
    niri_gpu = compositor.get("gpu_engine_busy_pct", {})
    cpu_keys = ("known_cpu_pct_one_core_with_browser_scopes",
                "cgroup_cpu_pct_one_core", "cpu_pct_one_core")
    cadence, notes = trace_metrics(raw, path, side, meta.get("target_fps"))
    row = {**meta, "tag": tag, "side": side, "raw": str(path),
           "elapsed_s": raw.get("elapsed_s"),
           "cpu_pct": next((player[key] for key in cpu_keys if key in player), None),
           "rss_mib": player.get("median_rss_mib"), "peak_rss_mib": player.get("peak_rss_mib"),
           "pss_mib": player.get("median_pss_mib"), "peak_pss_mib": player.get("peak_pss_mib"),
           "gpu_render_pct": gpu.get("drm-engine-render"), "gpu_video_pct": gpu.get("drm-engine-video"),
           "gpu_memory_kib": player.get("gpu_memory_kib"),
           "niri_cpu_pct": compositor.get("cpu_pct_one_core"),
           "niri_gpu_render_pct": niri_gpu.get("drm-engine-render"),
           "niri_gpu_video_pct": niri_gpu.get("drm-engine-video"),
           "niri_gpu_memory_kib": compositor.get("gpu_memory_kib"),
           "niri_rss_mib": compositor.get("median_rss_mib"),
           "niri_peak_rss_mib": compositor.get("peak_rss_mib"),
           "niri_pss_mib": compositor.get("median_pss_mib"),
           "niri_peak_pss_mib": compositor.get("peak_pss_mib"),
           "cadence": cadence,
           "notes": notes}
    for key in ("error", "ww_item", "null_audio"):
        if key in raw:
            row[key] = raw[key]
    return row


BASELINE_COLUMNS = {
    "cpu": "cpu_pct", "rss": "rss_mib", "pss": "pss_mib", "gpu render": "gpu_render_pct",
    "gpu video": "gpu_video_pct", "niri cpu": "niri_cpu_pct", "niri gpu render": "niri_gpu_render_pct",
}


def parse_baseline(markdown):
    result = {}
    sections = re.split(r"(?m)^##\s+", markdown)
    for section in sections:
        title, _, body = section.partition("\n")
        match = re.search(r"\(([0-9]+)\)", title)
        if not match:
            continue
        columns, samples = [], {}
        for line in body.splitlines():
            if not line.startswith("|"):
                continue
            cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
            if cells[0] == "Сторона":
                columns = [BASELINE_COLUMNS.get(cell.split(",", 1)[0].lower()) for cell in cells]
                samples = {}
            elif cells[0] in ("H A1", "H A2") and columns:
                metrics = {}
                for key, cell in zip(columns, cells):
                    if key:
                        try:
                            metrics[key] = float(cell.lstrip("≥").strip().replace(",", "."))
                        except ValueError:
                            continue
                samples[cells[0]] = metrics
                if set(samples) == {"H A1", "H A2"}:
                    result[match[1]] = medians(samples.values())
    return result


def medians(rows):
    data = {}
    for row in rows:
        for key, value in row.items():
            # Rows also carry labels such as interval_source; only numbers have medians.
            if isinstance(value, (int, float)) and not isinstance(value, bool):
                data.setdefault(key, []).append(value)
    return {key: statistics.median(values) for key, values in data.items()}


def ratio(a, b):
    return a / b if a is not None and b is not None and b != 0 else None


RESOURCE_COLS = [
    ("CPU, % ядра", "cpu_pct"),
    ("RSS мед/пик, МиБ", "rss_mib", "peak_rss_mib"),
    ("PSS мед/пик, МиБ", "pss_mib", "peak_pss_mib"),
    ("GPU Render, %", "gpu_render_pct"),
    ("GPU Video, %", "gpu_video_pct"),
    ("GPU total мед/пик, МиБ", "gpu_total_median", "gpu_total_peak"),
    ("GPU resident мед/пик, МиБ", "gpu_resident_median", "gpu_resident_peak"),
    ("niri CPU, % ядра", "niri_cpu_pct"),
    ("niri GPU Render, %", "niri_gpu_render_pct"),
    ("niri GPU Video, %", "niri_gpu_video_pct"),
    ("niri GPU total мед/пик, МиБ", "niri_gpu_total_median", "niri_gpu_total_peak"),
    ("niri GPU resident мед/пик, МиБ", "niri_gpu_resident_median", "niri_gpu_resident_peak"),
]
CADENCE_COLS = [
    ("Буферов/с", "buffers_per_second"), ("Commit/с", "commits_per_second"),
    ("Пустые commit, %", "empty_commit_pct"), ("Presented/с", "presented_per_second"),
    ("p50, мс", "p50_ms"), ("p95, мс", "p95_ms"), ("p99, мс", "p99_ms"),
    ("σ, мс", "stddev_ms"), ("Пропуски", "misses"),
]


def resources(row):
    result = {key: row[key] for _, *keys in RESOURCE_COLS for key in keys if key in row}
    for prefix in ("gpu", "niri_gpu"):
        memory = row.get(f"{prefix}_memory_kib") or {}
        for key in ("total", "resident"):
            for stat in ("median", "peak"):
                value = memory.get(key, {}).get(stat)
                if value is not None:
                    result[f"{prefix}_{key}_{stat}"] = value / 1024
    return result


def fmt(value, precision=2):
    return "—" if value is None else f"{value:.{precision}f}".replace(".", ",")


def markdown_text(value):
    return " ".join(str(value).split()).replace("|", r"\|")


def table(columns, rows, metrics, baseline=None, cadence=False):
    yield "| Прогон | " + " | ".join(col for col, *_ in columns) + " |"
    yield "|---|" + "---:|" * len(columns)

    def line(label, values):
        fields = [" / ".join(fmt(values.get(key)) for key in keys) for _, *keys in columns]
        return "| " + " | ".join([label, *fields]) + " |"

    by_side = {"rust": [], "ww": []}
    for tag, side in ORDER.items():
        row = rows.get(tag)
        label = tag
        if cadence and side == "ww":
            label += " (commit)"
        values = {}
        if row:
            if row.get("error"):
                label += " (сбой)"
            else:
                values = metrics(row)
                by_side[side].append(values)
        yield line(label, values)
    a, b = (medians(by_side[side]) for side in ("rust", "ww"))
    yield line("медиана A" + (" (presented)" if cadence else ""), a)
    yield line("медиана B" + (" (commit)" if cadence else ""), b)
    yield line("A/B", {key: ratio(a[key], b.get(key)) for key in a})
    if baseline:
        yield line("было (H)", baseline)


def render_report(out, metadata, rows, baseline, expected=None):
    errors = sum("error" in row for row in rows)
    total = f" из {expected}" if expected is not None else ""
    lines = [
        "# Ночной нагрузочный замер Rust и Waywallen 0.6.1",
        "",
        f"Итог — успешных прогонов {len(rows) - errors}{total}, сбоев {errors}. "
        "A/B — отношение построчных медиан успешных прогонов, CPU указан в процентах одного ядра.",
        "Интервалы Rust рассчитаны по presented. Интервалы Waywallen рассчитаны по commit с буфером. "
        "Отношения интервалов сравнивают эти два вида событий.",
        "",
    ]
    compared = {"rust": 0, "ww": 0, "equal": 0}
    for meta in metadata:
        cpu = {side: [row["cpu_pct"] for row in rows if row["id"] == meta["id"]
                      and row["side"] == side and not row.get("error") and row["cpu_pct"] is not None]
               for side in ("rust", "ww")}
        if cpu["rust"] and cpu["ww"]:
            a, b = (statistics.median(cpu[side]) for side in ("rust", "ww"))
            if a == b:
                compared["equal"] += 1
            else:
                compared["rust" if a < b else "ww"] += 1
    if sum(compared.values()):
        lines += [f"Из {sum(compared.values())} обоев с данными обеих сторон медиана CPU ниже у Rust "
                  f"на {compared['rust']}, у Waywallen на {compared['ww']}. "
                  f"Совпадений {compared['equal']}.", ""]
    for meta in metadata:
        ident = meta["id"]
        group = {row["tag"]: row for row in rows if row["id"] == ident}
        lines += [
            f"## {markdown_text(meta['title'])} ({ident}), {meta.get('type') or '—'}, "
            f"Rust {meta.get('rust_mode') or '—'}, прогрев {fmt(meta.get('warmup_s'), 0)} с, "
            f"окно {fmt(meta.get('measure_s'), 0)} с, цель {fmt(meta.get('target_fps'))} FPS",
            "",
        ]
        outputs = meta.get("outputs") or ["HDMI-A-1", "eDP-1"]
        comparable = len(outputs) == 2
        if baseline.get(ident) and not comparable:
            lines += [f"«Было (H)» несопоставимо: в H было 2 выхода, здесь {len(outputs)} ({', '.join(outputs)}).", ""]
        if meta.get("service_running"):
            lines += ["Сервис wallarium работал во время прогона (--service-running-ok): "
                      "его слои и нагрузка на niri и GPU присутствовали.", ""]
        lines += [*table(RESOURCE_COLS, group, resources, baseline.get(ident) if comparable else None), ""]
        for output in outputs:
            lines += [f"### Темп на {output}", "",
                      *table(CADENCE_COLS, group, lambda row: row["cadence"].get(output, {}), cadence=True), ""]
        for row in group.values():
            messages = ([row["error"]] if row.get("error") else []) + row["notes"]
            if row.get("null_audio") and meta.get("type") == "video":
                streams = row["null_audio"]
                if not (streams["pids_before"] or streams["pids_after"]):
                    messages.append("На проверках приватного сокета не было sink-input.")
            lines += [f"- {row['tag']} — {markdown_text(message)}" for message in messages]
        lines.append("")
    (out / "report.md").write_text("\n".join(lines) + "\n", encoding="utf-8")


def append_row(path, row):
    with path.open("a", encoding="utf-8") as stream:
        stream.write(json.dumps(row, ensure_ascii=False) + "\n")


def raw_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def legacy_meta(ident, first):
    title, kind, mode, fps = LEGACY.get(ident, (ident, None, None, None))
    elapsed = first.get("elapsed_s")
    return {"id": ident, "title": title, "type": kind, "rust_mode": mode, "ww_mode": "layer-shell",
            "warmup_s": first.get("warmup_s"), "measure_s": round(elapsed) if elapsed is not None else None,
            "target_fps": fps, "rust_build": "H", "outputs": ["HDMI-A-1", "eDP-1"]}


def report_only(args, baseline):
    source = args.report_only
    if not source.is_dir():
        raise RuntimeError(f"report source is not a directory: {source}")
    if args.out == source or args.out.is_relative_to(source):
        raise RuntimeError("--out must be outside --report-only")
    metadata, rows = [], []
    if (source / "meta.json").is_file() or any((source / f"{tag}.json").is_file() for tag in ORDER):
        folders = [source]
    else:
        folders = sorted(p for p in source.iterdir() if p.is_dir() and (p / "meta.json").is_file())
    if not folders:
        raise RuntimeError(f"no runs found in {source}")
    for folder in folders:
        runs = {tag: folder / f"{tag}.json" for tag in ORDER if (folder / f"{tag}.json").is_file()}
        if (folder / "meta.json").is_file():
            meta = raw_json(folder / "meta.json")
        elif args.id:
            meta = legacy_meta(args.id, raw_json(next(iter(runs.values()))))
        else:
            raise RuntimeError("provide --id for a single wallpaper directory without meta.json")
        metadata.append(meta)
        for tag, path in runs.items():
            rows.append(row_from_raw(meta, tag, raw_json(path), path))
    args.out.mkdir(parents=True)
    row_path = args.out / "rows.jsonl"
    row_path.touch()
    for row in rows:
        append_row(row_path, row)
    render_report(args.out, metadata, rows, baseline)
    return 0


def error_raw(path, error):
    raw = raw_json(path) if path.is_file() else {}
    raw["error"] = str(error) or type(error).__name__
    save(path, raw)
    return raw


def live_run(args, main_dir, baseline):
    tags = [tag for tag, side in ORDER.items() if side in args.sides]
    if args.smoke:
        args.ids, args.sides = args.ids[:1], args.sides[:1]
        tags = [next(tag for tag in tags if ORDER[tag] == args.sides[0])]
    global SERVICE_RUNNING_OK
    if args.service_running_ok:
        if args.sides != ["ww"]:
            raise RuntimeError("--service-running-ok is only for --sides ww")
        SERVICE_RUNNING_OK = True
    use_outputs(connected_outputs())
    wallpapers = [Wallpaper.read(ident, args) for ident in args.ids]
    wayland, npid = preflight(args, wallpapers, main_dir)
    desktop = Desktop(args.switch_workspaces, args.smoke)
    args.out.mkdir(parents=True)
    rows = []
    metadata = [wall.meta for wall in wallpapers]
    row_path = args.out / "rows.jsonl"
    row_path.touch()
    tmp = None
    old_handlers = {sig: signal.signal(sig, interrupted) for sig in (signal.SIGINT, signal.SIGTERM)}
    prefix = f"night-load-{os.getpid()}-{uuid4().hex[:8]}"
    try:
        for meta in metadata:
            folder = args.out / meta["id"]
            folder.mkdir()
            save(folder / "meta.json", meta)
        desktop.prepare()
        with defer_interrupts():
            tmp = Path(tempfile.mkdtemp(prefix="wlr-load-", dir="/tmp"))
        if args.keep_tmp:
            print(f"temporary directory: {tmp}", flush=True)
        ww, prep_errors = None, {}
        if "ww" in args.sides:
            try:
                ww, prep_errors = prepare_ww(args, tmp, wayland, wallpapers, prefix)
            except CleanupError:
                raise
            except (RuntimeError, OSError, ValueError, subprocess.SubprocessError, sqlite3.Error) as error:
                prep_errors = {wall.meta["id"]: f"Waywallen preparation: {error}" for wall in wallpapers}
        for wallpaper in wallpapers:
            ident = wallpaper.meta["id"]
            folder = args.out / ident
            for tag in tags:
                path = folder / f"{tag}.json"
                fatal = None
                try:
                    require_clear_background()
                    if not args.smoke:
                        require_visible(desktop.expected)
                    if ORDER[tag] == "ww" and ident in prep_errors:
                        raise RuntimeError(prep_errors[ident])
                    raw = run_tag(args, desktop, ww, wallpaper, tag, folder, tmp, wayland, npid, prefix)
                    row = row_from_raw(wallpaper.meta, tag, raw, path)
                except (Interrupted, CleanupError, OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
                    raw = error_raw(path, error)
                    row = row_from_raw(wallpaper.meta, tag, raw, path)
                    if isinstance(error, (Interrupted, CleanupError)):
                        fatal = error
                with defer_interrupts():
                    append_row(row_path, row)
                    rows.append(row)
                    print(json.dumps(row, ensure_ascii=False), flush=True)
                if fatal:
                    raise fatal
    finally:
        try:
            with defer_interrupts():
                try:
                    desktop.restore()
                finally:
                    try:
                        if tmp is not None and not args.keep_tmp:
                            shutil.rmtree(tmp)
                    finally:
                        render_report(args.out, metadata, rows, baseline, len(tags) * len(wallpapers))
        finally:
            for sig, handler in old_handlers.items():
                signal.signal(sig, handler)
    return int(any("error" in row for row in rows))


def list_arg(parser, raw, option, valid):
    values = [part.strip() for part in raw.split(",")]
    if len(values) != len(set(values)) or not all(valid(value) for value in values):
        parser.error(f"{option} requires a comma-separated list of distinct valid values")
    return values


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--set", default=DEFAULT_IDS)
    parser.add_argument("--sides", default="rust,ww")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--bin-dir", type=Path, default=RUST_BIN)
    parser.add_argument("--cef-runtime", type=Path, default=CEF)
    parser.add_argument("--waywallen", type=Path, default=WAYWALLEN)
    parser.add_argument("--warmup", type=int, default=5)
    parser.add_argument("--measure", type=int, default=15)
    parser.add_argument("--web-warmup", type=int, default=10)
    parser.add_argument("--web-measure", type=int, default=20)
    parser.add_argument("--rust-mode", choices=("background", "mirror"), default="background")
    parser.add_argument("--audio", choices=("mute", "null"), default="mute")
    parser.add_argument("--switch-workspaces", action="store_true")
    parser.add_argument("--no-pause-check", action="store_true")
    parser.add_argument("--service-running-ok", action="store_true",
                        help="only with --sides ww: allow the live service and ignore its layers")
    parser.add_argument("--keep-tmp", action="store_true")
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--report-only", type=Path)
    parser.add_argument("--id")
    parser.add_argument("--baseline", type=Path)
    args = parser.parse_args()
    if os.path.lexists(args.out.expanduser()):
        parser.error(f"--out already exists: {args.out}")
    for key in ("out", "bin_dir", "cef_runtime", "waywallen", "report_only", "baseline"):
        path = getattr(args, key)
        if path is not None:
            setattr(args, key, path.expanduser().resolve())
    if args.id and not re.fullmatch(r"[0-9]+", args.id):
        parser.error("--id must be a Workshop ID")
    try:
        main_dir = checkout()
        baseline_path = args.baseline or main_dir / "artifacts/waywallen-compare/perf/physical.md"
        baseline = parse_baseline(baseline_path.read_text(encoding="utf-8")) if baseline_path.is_file() else {}
        if args.report_only:
            return report_only(args, baseline)
        args.ids = list_arg(parser, args.set, "--set", lambda value: bool(re.fullmatch(r"[0-9]+", value)))
        args.sides = list_arg(parser, args.sides, "--sides", ("rust", "ww").__contains__)
        if min(args.warmup, args.web_warmup) < 0 or min(args.measure, args.web_measure) < 1:
            parser.error("warmup must be nonnegative and measure must be positive")
        return live_run(args, main_dir, baseline)
    except Interrupted as error:
        print(str(error), file=sys.stderr)
        return 128 + error.signum
    except (KeyError, OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
