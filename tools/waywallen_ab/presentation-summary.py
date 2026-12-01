import collections
import json
from pathlib import Path
import re
import sys

output_name = re.compile(r'wl_output#(\d+)\.name\("([^"]+)"\)')
feedback_output = re.compile(r'wp_presentation_feedback#(\d+)\.sync_output\(wl_output#(\d+)\)')
presented = re.compile(r'wp_presentation_feedback#(\d+)\.presented\(')
pattern = {
    "buffers": re.compile(r'->\s+wl_surface[#@](\d+)\.attach\((?:wl_buffer|object)'),
    "commits": re.compile(r'->\s+wl_surface[#@](\d+)\.commit\(\)'),
    "feedback": re.compile(r'->\s+wp_presentation[#@](\d+)\.feedback'),
}
OUTPUT_NAME = re.compile(r'\bwl_output[#@](\d+)\.name\("([^"]+)"\)')
SYNC_OUTPUT = re.compile(r'wp_presentation_feedback[#@](\d+)\.sync_output\(wl_output[#@](\d+)\)')
PRESENTED_TIME = re.compile(
    r'wp_presentation_feedback[#@](\d+)\.presented\(\s*(\d+),\s*(\d+),\s*(\d+),'
)
DISCARDED = re.compile(r'wp_presentation_feedback[#@](\d+)\.discarded\(')


def presented_timestamps(lines):
    """Return compositor presentation times in ns, keyed by physical output."""
    names = collections.defaultdict(set)
    pending = collections.defaultdict(set)
    times = collections.defaultdict(list)
    for active, line in lines:
        name = OUTPUT_NAME.search(line)
        if name:
            names[name[1]].add(name[2])
        sync = SYNC_OUTPUT.search(line)
        if sync:
            pending[sync[1]].add(sync[2])
        discard = DISCARDED.search(line)
        if discard:
            pending.pop(discard[1], None)
        event = PRESENTED_TIME.search(line)
        if event:
            output_ids = pending.pop(event[1], set())
            outputs = set().union(*(names[ident] for ident in output_ids))
            if active and len(outputs) == 1:
                seconds = (int(event[2]) << 32) | int(event[3])
                times[next(iter(outputs))].append(seconds * 10**9 + int(event[4]))
    return dict(times)


def measure(manifest):
    data = json.loads(manifest.read_text())
    traces = data.get("wayland_traces") or [data.get("wayland_trace")]
    if not traces[0]:
        return {}
    results = {}
    for trace in traces:
        start, stop = trace["offsets"]
        log = Path(trace["path"]).read_bytes()
        before = log[:start].decode(errors="replace")
        window = log[start:stop].decode(errors="replace")
        names = collections.defaultdict(set)
        for ident, output in output_name.findall(before + window):
            names[ident].add(output)
        pending = collections.defaultdict(collections.deque)
        totals = collections.Counter()
        for row in window.splitlines():
            match = feedback_output.search(row)
            if match:
                pending[match[1]].append(match[2])
            match = presented.search(row)
            if match:
                output = names[pending[match[1]].popleft()] if pending[match[1]] else set()
                totals[", ".join(sorted(output)) if output else "unbound"] += 1
        results[Path(trace["path"]).name] = {
            **{k: collections.Counter(regex.findall(window)) for k, regex in pattern.items()},
            "presented_by_output": totals,
            "presented_per_second": {k: v / data["elapsed_s"] for k,v in totals.items()},
        }
    return results


if __name__ == "__main__":
    for arg in sys.argv[1:]:
        print(arg, json.dumps(measure(Path(arg))))
