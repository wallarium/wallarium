#!/usr/bin/python3
import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import re
import statistics

OUTPUT = re.compile(r'\bwl_output[#@](\d+)\.name\("([^"]+)"\)')
LAYER = re.compile(r'->.*\.get_layer_surface\(.*?wl_surface[#@](\d+), wl_output[#@](\d+),')
BUFFER = re.compile(r'->.*\.create_immed\(new id wl_buffer[#@](\d+), (\d+), (\d+),')
EVENT = re.compile(r'\[(\d+):(\d+):(\d+\.\d+)\].*?->\s+wl_surface[#@](\d+)\.(attach|commit)\((.*)\)')
ATTACH = re.compile(r'^(?:wl_buffer[#@]|object#)(\d+)')
TIMED_SURFACE = re.compile(
    r'\[\s*((?:\d+:){0,2}\d+\.\d+)\].*?->\s+'
    r'wl_surface[#@](\d+)\.(attach|commit)\(([^)]*)\)'
)


def timestamp_ns(stamp):
    parts = stamp.split(":")
    whole, fraction = parts[-1].split(".")
    if len(parts) == 1:
        # libwayland's classic debug timestamp is a wrapping count of ms.
        return int(whole) * 1_000_000 + int((fraction + "000000")[:6]), 2**32 * 1_000
    hours_minutes = [int(part) for part in parts[:-1]]
    seconds = int(whole)
    for power, amount in enumerate(reversed(hours_minutes), 1):
        seconds += amount * 60**power
    return seconds * 10**9 + int((fraction + "000000000")[:9]), 86400 * 10**9


def interval_stats(times, target_fps, wrap=None):
    gaps = []
    for a, b in zip(times, times[1:]):
        gap = b - a
        if wrap and gap < -(wrap // 2):
            gap += wrap
        if gap >= 0:
            gaps.append(gap)
    if not gaps:
        return {}
    gaps.sort()
    return {
        "p50_ms": statistics.median(gaps) / 1e6,
        "p95_ms": gaps[math.ceil(len(gaps) * .95) - 1] / 1e6,
        "p99_ms": gaps[math.ceil(len(gaps) * .99) - 1] / 1e6,
        "stddev_ms": statistics.pstdev(gaps) / 1e6,
        "misses": sum(gap * target_fps > 1_500_000_000 for gap in gaps) if target_fps else None,
    }


def trace_lines(trace, offsets):
    """Read through the window end, keeping startup events for object mappings."""
    start, end = offsets
    with trace.open("rb") as stream:
        while stream.tell() < end:
            position = stream.tell()
            line = stream.readline(end - position)
            if not line.endswith(b"\n"):
                break
            yield position >= start, line.decode(errors="replace")


def output_cadence(trace, offsets, seconds, target_fps, waywallen=False):
    # Waywallen's renderer and display clients can reuse the same Wayland
    # object IDs. The daemon labels the layer-shell child's stderr.
    if waywallen:
        labeled = any("display-layer-shell:" in line for _, line in trace_lines(trace, offsets))
    else:
        labeled = False
    names = defaultdict(set)
    surface_ids = defaultdict(set)
    surface_counts = defaultdict(lambda: {"buffers": 0, "commits": 0, "buffer_commits": 0})
    waiting = set()
    times = defaultdict(list)
    wraps = {}
    for active, line in trace_lines(trace, offsets):
        if labeled and "display-layer-shell:" not in line:
            continue
        named = OUTPUT.search(line)
        if named:
            names[named[1]].add(named[2])
        layer = LAYER.search(line)
        if layer:
            surface_ids[layer[1]].add(layer[2])
        event = TIMED_SURFACE.search(line)
        if not event:
            continue
        stamp, surface, verb, args = event.groups()
        if verb == "attach":
            if ATTACH.match(args.lstrip()):
                waiting.add(surface)
                if active:
                    surface_counts[surface]["buffers"] += 1
            else:
                waiting.discard(surface)
        elif verb == "commit":
            if active:
                surface_counts[surface]["commits"] += 1
                if surface in waiting:
                    surface_counts[surface]["buffer_commits"] += 1
                    time_ns, wraps[surface] = timestamp_ns(stamp)
                    times[surface].append(time_ns)
            waiting.discard(surface)
    by_output = defaultdict(list)
    ambiguous = set()
    for surface, ids in surface_ids.items():
        outputs = set().union(*(names[ident] for ident in ids))
        if len(outputs) == 1:
            by_output[next(iter(outputs))].append(surface)
        elif surface in surface_counts:
            ambiguous.update(outputs)
    results = {}
    for output, surfaces in by_output.items():
        if output in ambiguous:
            continue
        buffers = sum(surface_counts[s]["buffers"] for s in surfaces)
        commits = sum(surface_counts[s]["commits"] for s in surfaces)
        buffered = sum(surface_counts[s]["buffer_commits"] for s in surfaces)
        result = {"buffers_per_second": buffers / seconds, "commits_per_second": commits / seconds,
                  "empty_commit_pct": 100 * (commits - buffered) / commits if commits else None}
        if waywallen:
            # For intervals, follow the busiest one if a display recreated its surface.
            surface = max(surfaces, key=lambda key: len(times[key]))
            result.update(interval_stats(times[surface], target_fps, wraps.get(surface)))
        results[output] = result
    return results, sorted(ambiguous)


def parse(trace, offsets, seconds):
    contents = trace.read_bytes()
    initial = contents[:offsets[0]].decode(errors="replace")
    active = contents[offsets[0]:offsets[1]].decode(errors="replace")
    outputs = defaultdict(set)
    surface_outputs = defaultdict(set)
    buffers = defaultdict(set)
    for line in (initial + active).splitlines():
        named = OUTPUT.search(line)
        if named:
            outputs[named[1]].add(named[2])
        layer = LAYER.search(line)
        if layer:
            surface_outputs[layer[1]].update(outputs[layer[2]] or {"unknown"})
        image = BUFFER.search(line)
        if image:
            buffers[image[1]].add((int(image[2]), int(image[3])))
    waiting = {}
    used_sizes = defaultdict(set)
    commits = defaultdict(list)
    for line in active.splitlines():
        event = EVENT.search(line)
        if not event:
            continue
        hours, minutes, sec, surface, verb, args = event.groups()
        if verb == "attach":
            buffer = ATTACH.search(args)
            if buffer:
                waiting[surface] = buffer[1]
        if verb == "commit" and surface in waiting:
            used_sizes[surface].update(buffers[waiting.pop(surface)])
            timestamp = 3600 * int(hours) + 60 * int(minutes) + float(sec)
            commits[surface].append(timestamp)
    result = {}
    for surface, series in commits.items():
        gaps = sorted((b - a) * 1e3 for a,b in zip(series,series[1:]) if b >= a)
        result[surface] = {
            "possible_outputs": sorted(surface_outputs[surface]),
            "possible_dmabuf_sizes": sorted(used_sizes[surface]),
            "commits": len(series), "commits_per_second": len(series) / seconds,
            "median_gap_ms": statistics.median(gaps) if gaps else None,
            "p95_gap_ms": gaps[math.ceil(len(gaps) * 0.95) - 1] if gaps else None,
        }
    return result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("run", type=Path)
    args = parser.parse_args()
    run = json.loads(args.run.read_text())
    traces = run.get("wayland_traces") or [run.get("wayland_trace")]
    if not traces[0]:
        raise SystemExit("No Wayland trace was captured for this run.")
    parsed = {Path(trace["path"]).name: parse(Path(trace["path"]), trace["offsets"], run["elapsed_s"])
              for trace in traces}
    result = next(iter(parsed.values())) if len(parsed) == 1 else parsed
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
