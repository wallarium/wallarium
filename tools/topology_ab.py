#!/usr/bin/python3
"""Window vs Shared-1 on one build: interleaved `bench cell` runs, raw JSON and a table.

usage: topology_ab.py --bin PATH --out DIR [--reps N] [--warmup S] [--window S]
                      [--only CASE[,CASE...]] [--dry-run]
       topology_ab.py --summary DIR

Each case is a scene x output configuration; for every repetition the order is
W S S W (ABBA), so --reps 4 gives 8 runs per topology. Every run is a separate
process (`wallarium bench cell`), offscreen on a synthetic vblank output;
nothing touches the live service. Metrics per run: user-space instructions per
frame and per second (decision `shared/bench-instructions-per-frame`), CPU ms/s, wakeups/s (schedstat
timeslices, all threads but the bench monitor), PSS/RSS, DRM fdinfo GPU engine
time and resident memory, presents/s, present interval and production age
quantiles. The summary gives medians per topology and the Shared/Window ratio
of medians with a bootstrap 95 % interval.
"""
import argparse
import json
import os
from pathlib import Path
import random
import statistics
import subprocess
import sys
import time

WORKSHOP = Path.home() / '.local/share/Steam/steamapps/workshop/content/431960'
ASSETS = Path.home() / '.local/share/Steam/steamapps/common/wallpaper_engine/assets'
ROOT = Path(__file__).resolve().parent.parent

SCENES = {
    'static': (ROOT / 'fixtures/scenes/layered-anchors', 'source'),
    '1888636115': (WORKSHOP / '1888636115', 'source'),
    'video': (WORKSHOP / '1529501284', 'source'),
}

# id -> (scene, output HZ:CAP, divisor or None)
CASES = {
    'static-cap60@120': ('static', '120:60', None),
    '1888636115-cap60@120': ('1888636115', '120:60', None),
    '1888636115-cap30@120': ('1888636115', '120:30', None),
    '1888636115-div2@120': ('1888636115', '120:60', 2),
    'video-cap60@120': ('video', '120:60', None),
    'video-cap30@120': ('video', '120:30', None),
}


def cell(binary, case, topology, warmup, window, log):
    scene, output, divisor = CASES[case]
    path, presentation = SCENES[scene]
    argv = [str(binary), 'bench', 'cell', '--topology', topology, '--scene', str(path),
            '--presentation', presentation, '--warmup', str(warmup), '--window', str(window),
            '--output', output]
    if divisor:
        argv += ['--divisor', str(divisor)]
    worker = Path(binary).parent / 'wlr-script-worker'
    if worker.exists():
        argv += ['--script-worker', str(worker)]
    # The installed service decodes Video with VA-API through this helper.
    hwdec = Path(binary).parent / 'wlr-video-hwdec'
    if hwdec.exists():
        argv += ['--video-hwdec', str(hwdec)]
    if ASSETS.is_dir():
        argv += ['--assets', str(ASSETS)]
    with open(log, 'a') as err:
        err.write(f'\n=== {time.strftime("%H:%M:%S")} {case} {topology}: {" ".join(argv)}\n')
        err.flush()
        child = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=err, text=True)
        # Memory from outside: PSS alone drops when the kernel reclaims idle
        # pages under memory pressure, so swapped PSS is added back (SwapPss).
        samples = []
        while child.poll() is None:
            sample = memory_sample(child.pid)
            if sample:
                sample['workers_pss_kib'] = sum(
                    (memory_sample(pid) or {}).get('pss_kib', 0) for pid in children(child.pid))
                samples.append(sample)
            time.sleep(0.5)
        stdout = child.stdout.read()
    if child.returncode != 0:
        raise RuntimeError(f'{case} {topology}: exit {child.returncode}, see {log}')
    line = next(l for l in reversed(stdout.splitlines()) if l.startswith('BENCH_CELL '))
    run = json.loads(line[len('BENCH_CELL '):])
    if samples:
        # The last full sample is taken within 0.5 s of the window end.
        run['external_memory'] = {'last': samples[-1],
                                  'max_pss_swap_kib': max(s['pss_kib'] + s['swap_pss_kib'] for s in samples)}
    return run


def children(pid):
    found = []
    for entry in Path('/proc').iterdir():
        if entry.name.isdecimal():
            try:
                stat = (entry / 'stat').read_text()
            except OSError:
                continue
            if int(stat[stat.rindex(')') + 2:].split()[1]) == pid:
                found.append(int(entry.name))
    return found


def memory_sample(pid):
    try:
        rollup = Path(f'/proc/{pid}/smaps_rollup').read_text()
        status = Path(f'/proc/{pid}/status').read_text()
    except OSError:
        return None
    def field(text, key):
        for line in text.splitlines():
            if line.startswith(key):
                return int(line.split()[1])
        return 0
    if not field(rollup, 'Rss:'):
        return None
    return {'pss_kib': field(rollup, 'Pss:'), 'swap_pss_kib': field(rollup, 'SwapPss:'),
            'pss_anon_kib': field(rollup, 'Pss_Anon:'), 'pss_file_kib': field(rollup, 'Pss_File:'),
            'rss_kib': field(rollup, 'Rss:'), 'hwm_kib': field(status, 'VmHWM:')}


def metrics(run):
    w = run['window_s']
    d = run['displays'][0]
    presents = d['presents']
    threads = run['threads']
    ext = run.get('external_memory') or {}
    m = {
        'presents/s': presents / w,
        'cpu ms/s': sum(t['cpu_ns'] for t in threads) / 1e6 / w,
        'wakeups/s': sum(t['timeslices'] for t in threads) / w,
        'voluntary/s': sum(t['voluntary'] for t in threads) / w,
        'threads': len(threads),
        'loop iter/s': d['loop_iterations'] / w,
        'timeout disp/s': d['timeout_dispatches'] / w,
        'PSS MiB (in-process, end)': (run.get('pss_kib') or 0) / 1024,
        'PSS+SwapPss MiB (end)': ((ext.get('last') or {}).get('pss_kib', 0)
                                  + (ext.get('last') or {}).get('swap_pss_kib', 0)) / 1024 or None,
        'PSS+SwapPss MiB (max)': (ext.get('max_pss_swap_kib') or 0) / 1024 or None,
        'PSS anon+swap MiB (end)': ((ext.get('last') or {}).get('pss_anon_kib', 0)
                                    + (ext.get('last') or {}).get('swap_pss_kib', 0)) / 1024 or None,
        'workers PSS MiB (end)': (ext.get('last') or {}).get('workers_pss_kib', 0) / 1024,
        'PSS file MiB (end)': (ext.get('last') or {}).get('pss_file_kib', 0) / 1024 or None,
        'VmHWM MiB': ((ext.get('last') or {}).get('hwm_kib') or 0) / 1024 or None,
        'GPU resident MiB': sum((run.get('drm_resident_kib') or {}).values()) / 1024,
        'GPU total MiB': sum((run.get('drm_total_kib') or {}).values()) / 1024,
        'GPU render ms/s': (run.get('drm_engine_ns') or {}).get('render', 0) / 1e6 / w,
        'GPU video ms/s': (run.get('drm_engine_ns') or {}).get('video', 0) / 1e6 / w,
        'interval p50 ms': d['interval_p50_ms'],
        'interval p99 ms': d['interval_p99_ms'],
        'age p50 ms': d.get('age_p50_ms'),
        'age p99 ms': d['age_p99_ms'],
        'allocs/s': run['allocations'] / w,
    }
    if 'instructions' in run:
        m['Minstr/s'] = run['instructions'] / 1e6 / w
        m['Minstr/frame'] = run['instructions'] / 1e6 / presents if presents else None
        m['perf coverage'] = run.get('perf_coverage')
    return m


def ci_ratio(a, b, n=4000, seed=1):
    """Ratio of medians b/a with a percentile bootstrap 95 % interval."""
    rnd = random.Random(seed)
    point = statistics.median(b) / statistics.median(a)
    boots = sorted(statistics.median(rnd.choices(b, k=len(b))) /
                   statistics.median(rnd.choices(a, k=len(a))) for _ in range(n))
    return point, boots[int(0.025 * n)], boots[int(0.975 * n) - 1]


def fmt(x):
    if x is None:
        return '—'
    if abs(x) >= 100:
        return f'{x:.0f}'
    if abs(x) >= 10:
        return f'{x:.1f}'
    return f'{x:.3g}'


def summary(out):
    records = [json.loads(l) for l in (out / 'runs.jsonl').read_text().splitlines() if l]
    lines = []
    for case in dict.fromkeys(r['case'] for r in records):
        rows = [r for r in records if r['case'] == case]
        w = [metrics(r['run']) for r in rows if r['topology'] == 'window']
        s = [metrics(r['run']) for r in rows if r['topology'] == 'shared']
        lines += [f'\n### {case} (runs: window {len(w)}, shared {len(s)})\n',
                  '| metric | Window median [min–max] | Shared-1 median [min–max] | Shared/Window, 95 % CI |',
                  '|---|---|---|---|']
        for key in w[0]:
            a = [m[key] for m in w if m.get(key) is not None]
            b = [m[key] for m in s if m.get(key) is not None]
            if not a or not b:
                lines.append(f'| {key} | — | — | — |')
                continue
            cell_a = f'{fmt(statistics.median(a))} [{fmt(min(a))}–{fmt(max(a))}]'
            cell_b = f'{fmt(statistics.median(b))} [{fmt(min(b))}–{fmt(max(b))}]'
            if statistics.median(a) > 0 and min(a) > 0:
                p, lo, hi = ci_ratio(a, b)
                ratio = f'{p:.3f} [{lo:.3f}–{hi:.3f}]'
            elif statistics.median(a) == 0 and statistics.median(b) == 0:
                ratio = '= (0)'
            else:
                ratio = '—'
            lines.append(f'| {key} | {cell_a} | {cell_b} | {ratio} |')
    text = '\n'.join(lines) + '\n'
    (out / 'summary.md').write_text(text)
    print(text)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--bin', type=Path)
    ap.add_argument('--out', type=Path)
    ap.add_argument('--reps', type=int, default=2)
    ap.add_argument('--warmup', type=float, default=3)
    ap.add_argument('--window', type=float, default=15)
    ap.add_argument('--only')
    ap.add_argument('--summary', type=Path)
    args = ap.parse_args()
    if args.summary:
        summary(args.summary)
        return 0
    args.out.mkdir(parents=True, exist_ok=True)
    cases = args.only.split(',') if args.only else list(CASES)
    order = ['window', 'shared', 'shared', 'window'] * args.reps
    with open(args.out / 'meta.txt', 'a') as meta:
        meta.write(f'{time.strftime("%Y-%m-%dT%H:%M:%S")} bin={args.bin} reps={args.reps} '
                   f'warmup={args.warmup} window={args.window} cases={cases} '
                   f'loadavg={Path("/proc/loadavg").read_text().strip()}\n')
    for case in cases:
        for i, topology in enumerate(order):
            started = time.time()
            run = cell(args.bin, case, topology, args.warmup, args.window, args.out / 'cells.log')
            record = {'case': case, 'topology': topology, 'index': i, 'started': started,
                      'loadavg': Path('/proc/loadavg').read_text().split()[0], 'run': run}
            with open(args.out / 'runs.jsonl', 'a') as f:
                f.write(json.dumps(record) + '\n')
            m = metrics(run)
            print(f'{case} {i:2} {topology:6} fps={fmt(m["presents/s"])} '
                  f'Mi/frame={fmt(m.get("Minstr/frame"))} cpu={fmt(m["cpu ms/s"])}ms/s '
                  f'wake={fmt(m["wakeups/s"])}/s pss+swap={fmt(m["PSS+SwapPss MiB (end)"])} hwm={fmt(m["VmHWM MiB"])} '
                  f'gpu={fmt(m["GPU render ms/s"])}ms/s load={record["loadavg"]}', flush=True)
    summary(args.out)
    return 0


if __name__ == '__main__':
    sys.exit(main())
