#!/usr/bin/python3
"""Rust vs upstream (Almamu linux-wallpaperengine) CPU / RAM / GPU on the desktop.

Repeats the 2026-11-13 comparison without touching the live service. Each run
starts one engine as a background layer on
--output (default HDMI-A-1, 2560x1440, scale 1) at 30 FPS with sound off, waits
--warmup s, samples the process tree once a second for --measure s, and lets it
end. Order per scene is --order (ABBAAB as in 2026-11-13; A = Rust, B = upstream).
Per run: medians of the 1 s samples; per scene and engine: median over runs.

Metrics per sample (root + descendants): CPU % of one core (utime+stime),
RSS and PSS (smaps_rollup), GPU busy % (fdinfo drm-engine-render delta), GPU
memory resident/total (fdinfo drm-resident-*/drm-total-*, clients deduplicated by
drm-pdev:drm-client-id). FPS is not measured (upstream has no counter).

Supply the upstream package binary with --upstream BIN or set WLR_UPSTREAM_PKG
to its path. To repeat the 2026-11-13 comparison, use the r643.a0ddce5 package
build from the report. The binary runs from its own directory with
LD_LIBRARY_PATH=<dir>/lib, like /usr/bin/linux-wallpaperengine of the package.
Isolation: own XDG_RUNTIME_DIR, absolute WAYLAND_DISPLAY, PULSE_SERVER nowhere,
Rust --audio-volume 0, upstream --silent --no-audio-processing. Engines end by
their own deadline (Rust --duration) or are stopped by their PID (upstream has
no duration flag); never by name. The live wallarium.service, the
manager, its state dir and discovery are not touched; both engines draw on top
of whatever the output shows.

Requirements checked before the first run: the output exists with the expected
mode and scale, its active workspace has no windows (a covered background gets
no frame callbacks), the binaries exist. Results: <out>/runs.jsonl (one line per
run with all samples) and <out>/summary.md.

usage:
  python3 -I tools/upstream_compare.py --set full|short|SCENE[,SCENE...] [--protocol nov13|quick]
         [--order ABBAAB] [--warmup S] [--measure S] [--output HDMI-A-1] [--out DIR]
         [--rust BIN] [--upstream BIN (defaults to WLR_UPSTREAM_PKG)] [--smoke]

--protocol nov13: ABBAAB, warm-up 30 s, 120 s measured (the 2026-11-13 protocol).
--protocol quick: ABBA, warm-up 10 s, 40 s measured. --smoke: AB, 0 + 5 s, one
scene, for checking the stand (each engine on screen for about 5 s).
"""
import argparse
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
WORKSHOP = Path.home() / '.local/share/Steam/steamapps/workshop/content/431960'
ASSETS = Path.home() / '.local/share/Steam/steamapps/common/wallpaper_engine/assets'
NOVIDEO = ROOT / 'artifacts/profile/3122339805-novideo'

# Scene lists. 1888636115 first: it is the 2026-11-13 scene, comparable with the report.
# name -> (project dir or None for the Workshop item, upstream extra args)
SCENES = {
    '1888636115': ['--set-property', 'tint=1'],   # Abstract Landscape, tint as 2026-11-13
    '1960285432': [],                             # video, h264 1920x1080
    '1529501284': [],                             # video, h264 1280x720
    '3122339805-novideo': [],                     # SceneScript, 49 scripts (local copy, no MP4-in-TEX)
    '3412342109': [],                             # Knight, 1 script
    '2210521967': [],                             # 10 scripts
    '3047405322': [],                             # 47 scripts, particles
    '2896887251': [],                             # 8 scripts
}
SETS = {
    'full': list(SCENES),
    'short': ['1888636115', '1960285432', '3122339805-novideo', '3412342109', '3047405322'],
}
PROTOCOLS = {'nov13': ('ABBAAB', 30, 120), 'quick': ('ABBA', 10, 40), 'smoke': ('AB', 0, 5)}
STARTUP = 3        # s between spawn and the warm-up start (process up, first frame)
RUST_TAIL = 3      # Rust --duration slack after the measure window


def project_dir(name):
    if name == '3122339805-novideo':
        if not (NOVIDEO / 'scene.json').is_file():
            NOVIDEO.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run([sys.executable, '-I', str(ROOT / 'tools/scene_novideo_copy.py'),
                            str(WORKSHOP / '3122339805'), str(NOVIDEO)], check=True)
        return NOVIDEO
    return WORKSHOP / name


def descendants(root):
    children = {}
    for entry in Path('/proc').iterdir():
        if entry.name.isdecimal():
            try:
                stat = (entry / 'stat').read_text()
            except OSError:
                continue
            children.setdefault(int(stat[stat.rindex(')') + 2:].split()[1]), []).append(int(entry.name))
    seen, stack = [root], list(children.get(root, []))
    while stack:
        pid = stack.pop()
        seen.append(pid)
        stack += children.get(pid, [])
    return seen


def kib_fields(text):
    fields = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) >= 3 and parts[-1] == 'kB':
            fields[parts[0].rstrip(':')] = int(parts[1])
    return fields


def drm_value_kib(value):
    number, _, unit = value.strip().partition(' ')
    scale = {'': 1 / 1024, 'KiB': 1, 'MiB': 1024, 'GiB': 1024 * 1024}.get(unit.strip(), 1)
    return int(number) * scale


def sample(pids):
    cpu_ticks = rss = pss = 0
    clients = {}
    for pid in pids:
        base = Path(f'/proc/{pid}')
        try:
            stat = (base / 'stat').read_text()
            fields = stat[stat.rindex(')') + 2:].split()
            cpu_ticks += int(fields[11]) + int(fields[12])
            rollup = kib_fields((base / 'smaps_rollup').read_text())
            rss += rollup.get('Rss', 0)
            pss += rollup.get('Pss', 0) + rollup.get('SwapPss', 0)
            for fd in (base / 'fdinfo').iterdir():
                try:
                    text = fd.read_text()
                except OSError:
                    continue
                if 'drm-client-id' not in text:
                    continue
                values = dict(line.split(':', 1) for line in text.splitlines() if ':' in line)
                key = values.get('drm-pdev', '').strip() + ':' + values['drm-client-id'].strip()
                clients[key] = values
        except (OSError, ValueError, IndexError):
            continue
    render_ns = resident = total = 0
    for values in clients.values():
        for key, value in values.items():
            if key.startswith('drm-engine-render') or key == 'drm-engine-gfx':
                render_ns += int(value.split()[0])
            elif key.startswith('drm-resident-'):
                resident += drm_value_kib(value)
            elif key.startswith('drm-total-'):
                total += drm_value_kib(value)
    return {'t': time.monotonic(), 'pids': len(pids), 'cpu_ticks': cpu_ticks, 'rss_kib': rss,
            'pss_kib': pss, 'drm_render_ns': render_ns, 'drm_resident_kib': resident,
            'drm_total_kib': total, 'drm_clients': len(clients)}


def per_second(samples, clk_tck):
    rows = []
    for a, b in zip(samples, samples[1:]):
        dt = b['t'] - a['t']
        rows.append({'cpu_pct': 100 * (b['cpu_ticks'] - a['cpu_ticks']) / clk_tck / dt,
                     'gpu_busy_pct': 100 * (b['drm_render_ns'] - a['drm_render_ns']) / 1e9 / dt,
                     'rss_mib': b['rss_kib'] / 1024, 'pss_mib': b['pss_kib'] / 1024,
                     'gpu_resident_mib': b['drm_resident_kib'] / 1024,
                     'gpu_total_mib': b['drm_total_kib'] / 1024})
    return rows


METRICS = ['cpu_pct', 'rss_mib', 'pss_mib', 'gpu_busy_pct', 'gpu_resident_mib', 'gpu_total_mib']


def command(engine, args, name, project, duration):
    if engine == 'A':
        return [str(args.rust), 'background', str(project), '--assets', str(ASSETS),
                '--monitor', args.output, '--duration', str(duration), '--fps', '30',
                '--audio-volume', '0'], str(ROOT), {}
    upstream = Path(args.upstream)
    bg = name if project == WORKSHOP / name else str(project)
    return ([str(upstream), '--screen-root', args.output, '--bg', bg, '--scaling', 'fill',
             '--clamp', 'border', '--layer', 'background', '--silent', '--no-audio-processing',
             '--fps', '30', *SCENES[name]],
            str(upstream.parent), {'LD_LIBRARY_PATH': str(upstream.parent / 'lib')})


def run_one(engine, args, name, project, env_base, clk_tck):
    duration = STARTUP + args.warmup + args.measure + RUST_TAIL
    argv, cwd, extra = command(engine, args, name, project, duration)
    log = args.out / f'{name}-{engine}-{time.time_ns()}.log'
    with log.open('w') as stream:
        child = subprocess.Popen(argv, cwd=cwd, env={**env_base, **extra}, stdout=stream,
                                 stderr=subprocess.STDOUT, start_new_session=True)
    samples, died = [], None
    try:
        start = time.monotonic()
        time.sleep(STARTUP + args.warmup)
        while time.monotonic() - start < STARTUP + args.warmup + args.measure + 1:
            if child.poll() is not None:
                died = child.returncode
                break
            samples.append(sample(descendants(child.pid)))
            time.sleep(max(0.0, 1.0 - (time.monotonic() - samples[-1]['t'])))
        if child.poll() is None and died is None and engine == 'B':
            child.terminate()                 # by PID; upstream has no duration flag
        child.wait(timeout=20)
    finally:
        if child.poll() is None:
            child.kill()                      # by PID
            child.wait()
    rows = per_second(samples, clk_tck)
    medians = {m: statistics.median(r[m] for r in rows) for m in METRICS} if rows else {}
    return {'scene': name, 'engine': engine, 'argv': argv, 'samples': samples,
            'medians': medians, 'seconds': len(rows), 'died_early': died, 'log': str(log)}


def preflight(args):
    outputs = json.loads(subprocess.run(['niri', 'msg', '--json', 'outputs'], check=True,
                                        capture_output=True, text=True, timeout=5).stdout)
    out = outputs.get(args.output)
    if not out or out.get('current_mode') is None:
        sys.exit(f'output {args.output} is not active')
    mode = out['modes'][out['current_mode']]
    found = (mode['width'], mode['height'], out['logical']['scale'])
    if found != (2560, 1440, 1.0) and not args.any_mode:
        sys.exit(f'{args.output} is {found}, protocol expects 2560x1440 scale 1 (--any-mode to accept)')
    workspaces = json.loads(subprocess.run(['niri', 'msg', '--json', 'workspaces'], check=True,
                                           capture_output=True, text=True, timeout=5).stdout)
    active = [w for w in workspaces if w['output'] == args.output and w['is_active']]
    if active and active[0]['active_window_id'] is not None and not args.covered_ok:
        sys.exit(f'active workspace on {args.output} has windows; show an empty one (or --covered-ok)')
    for binary in (args.rust, args.upstream):
        if not Path(binary).is_file():
            sys.exit(f'missing binary {binary}')
    return {'mode': mode, 'logical': out['logical']}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--set', required=True)
    parser.add_argument('--protocol', choices=PROTOCOLS, default='nov13')
    parser.add_argument('--order')
    parser.add_argument('--warmup', type=int)
    parser.add_argument('--measure', type=int)
    parser.add_argument('--output', default='HDMI-A-1')
    parser.add_argument('--out', type=Path)
    parser.add_argument('--rust', type=Path, default=ROOT / 'target/release/wallarium')
    parser.add_argument('--upstream', type=Path, default=os.environ.get('WLR_UPSTREAM_PKG') or None,
                        help='path to the upstream package binary (default: WLR_UPSTREAM_PKG)')
    parser.add_argument('--smoke', action='store_true')
    parser.add_argument('--any-mode', action='store_true')
    parser.add_argument('--covered-ok', action='store_true',
                        help='smoke only: run although windows cover the output')
    args = parser.parse_args()
    if args.upstream is None:
        parser.error('provide --upstream BIN or set WLR_UPSTREAM_PKG')
    if args.smoke:
        args.protocol = 'smoke'
    order, warmup, measure = PROTOCOLS[args.protocol]
    args.order = args.order or order
    args.warmup = warmup if args.warmup is None else args.warmup
    args.measure = measure if args.measure is None else args.measure
    names = SETS.get(args.set) or args.set.split(',')
    unknown = [n for n in names if n not in SCENES]
    if unknown:
        sys.exit(f'unknown scenes {unknown}; known: {list(SCENES)}')
    if args.smoke:
        names = names[:1]
    out_mode = preflight(args)
    args.out = args.out or ROOT / f'artifacts/upstream-compare/{time.strftime("%Y%m%dT%H%M%S")}-{args.set}-{args.protocol}'
    args.out.mkdir(parents=True, exist_ok=True)
    wayland = os.environ.get('WAYLAND_DISPLAY', '')
    if not wayland.startswith('/'):
        wayland = os.path.join(os.environ['XDG_RUNTIME_DIR'], wayland)
    runtime = tempfile.mkdtemp(prefix='wlr-upstream-compare.')
    os.chmod(runtime, 0o700)
    env_base = {**os.environ, 'XDG_RUNTIME_DIR': runtime, 'WAYLAND_DISPLAY': wayland,
                'PULSE_SERVER': 'unix:/nonexistent'}
    clk_tck = os.sysconf('SC_CLK_TCK')
    per_run = STARTUP + args.warmup + args.measure + RUST_TAIL + 2
    print(f'{len(names)} scenes x {len(args.order)} runs x ~{per_run} s = '
          f'~{len(names) * len(args.order) * per_run / 60:.0f} min -> {args.out}', flush=True)
    meta = {'date': time.strftime('%Y-%m-%dT%H:%M:%S%z'), 'output': args.output, **out_mode,
            'order': args.order, 'warmup': args.warmup, 'measure': args.measure,
            'rust': str(args.rust), 'upstream': str(args.upstream),
            'commit': subprocess.run(['git', '-C', str(ROOT), 'rev-parse', 'HEAD'],
                                     capture_output=True, text=True).stdout.strip(),
            'sha256': {str(b): subprocess.run(['sha256sum', str(b)], capture_output=True, text=True).stdout.split()[0]
                       for b in (args.rust, args.upstream)},
            'loadavg_before': Path('/proc/loadavg').read_text().strip()}
    (args.out / 'meta.json').write_text(json.dumps(meta, indent=2))
    results = []
    with (args.out / 'runs.jsonl').open('a') as runs:
        for name in names:
            project = project_dir(name)
            for engine in args.order:
                result = run_one(engine, args, name, project, env_base, clk_tck)
                runs.write(json.dumps(result) + '\n')
                runs.flush()
                results.append(result)
                m = result['medians']
                print(f'{name} {engine}: {result["seconds"]} s, died={result["died_early"]}, '
                      + ', '.join(f'{k}={v:.2f}' for k, v in m.items()), flush=True)
    write_summary(args, results)
    os.rmdir(runtime)
    return 0


def write_summary(args, results):
    lines = [f'# Rust (A) vs upstream (B): {args.set}, {args.order}, warm-up {args.warmup} s, '
             f'measure {args.measure} s', '',
             '| Scene | Metric | Rust | Upstream | Rust/Upstream | runs A/B |', '|---|---|---|---|---|---|']
    for name in dict.fromkeys(r['scene'] for r in results):
        for metric in METRICS:
            values = {e: [r['medians'][metric] for r in results
                          if r['scene'] == name and r['engine'] == e and r['medians']] for e in 'AB'}
            a = statistics.median(values['A']) if values['A'] else None
            b = statistics.median(values['B']) if values['B'] else None
            ratio = f'{a / b:.3f}' if a is not None and b else '—'
            fmt = lambda v: '—' if v is None else f'{v:.2f}'
            lines.append(f'| {name} | {metric} | {fmt(a)} | {fmt(b)} | {ratio} | '
                         f'{len(values["A"])}/{len(values["B"])} |')
    died = [f'{r["scene"]} {r["engine"]} (exit {r["died_early"]}, {r["log"]})' for r in results
            if r['died_early'] is not None]
    if died:
        lines += ['', 'Ended before the window closed: ' + '; '.join(died)]
    (args.out / 'summary.md').write_text('\n'.join(lines) + '\n')
    print('\n'.join(lines))


if __name__ == '__main__':
    raise SystemExit(main())
