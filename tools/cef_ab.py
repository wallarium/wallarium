#!/usr/bin/python3
"""Before/after A/B of the CEF hardware path (fix/web-cef-hardware) on both outputs.

Scenes:
  clock   2239404078 black_clock (a VizCompositorTh hot spot in the 2026-11-23 comparison)
  webgl   1087188303 Winter Sakura: petals drawn by WebGL (`getContext('experimental-webgl')`
          in js/index.js, requestAnimationFrame loop); visible in H in the
          2026-11-23 web check (artifacts/waywallen-compare/web/web-summary.tsv)

Each run starts one `wallarium background PROJECT --monitor OUT --fps 30
--mute --presentation-mode source --web-helper BIN/wlr-cef-helper --web-runtime RT`
per output (eDP-1 and HDMI-A-1, as origin-run-h-web.sh of 2026-11-23), waits
--warmup s and samples once a second for --measure s, then stops its own PIDs.
Order per scene is --order over the two builds (A = before, B = after).

Per run:
  - CPU % of one core of the whole tree (engines + bwrap + CEF helpers),
    utime+stime deltas of processes alive at both endpoints;
  - CPU % of every thread named VizCompositorTh (/proc/PID/task/*/comm and stat)
    in the tree, summed and per process;
  - frames per second per output: wl_surface.attach / commit and
    wp_presentation presented events in the WAYLAND_DEBUG=client trace of that
    output's engine, between the window's byte offsets;
  - GPU busy % (DRM fdinfo drm-engine-* deltas, clients deduplicated) and PSS;
  - hardware check of the CEF GPU process (helper with --type=gpu-process): its
    DRM fdinfo drivers (i915/xe = hardware), whether libvk_swiftshader / swrast /
    llvmpipe are mapped, the GL/ANGLE switches of its command line. `hardware`
    is true when it has a DRM client on a hardware driver and no software
    rasteriser mapped.

Isolation: own XDG_RUNTIME_DIR, absolute WAYLAND_DISPLAY, PULSE_SERVER nowhere,
--mute; the live service, manager, state dir and discovery are not touched. Both
outputs need an empty active workspace (a covered layer gets no frame
callbacks); --smoke skips that check and uses AB, 0 + 5 s.

usage:
  python3 -I tools/cef_ab.py --before DIR --after DIR --out DIR [--scenes clock,webgl]
         [--order ABBA] [--warmup 10] [--measure 20] [--cef-runtime DIR] [--smoke]
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time

WORKSHOP = Path.home() / '.local/share/Steam/steamapps/workshop/content/431960'
OUTPUTS = ('eDP-1', 'HDMI-A-1')
SCENES = {'clock': '2239404078', 'webgl': '1087188303'}
CLK = os.sysconf('SC_CLK_TCK')
SOFTWARE = re.compile(rb'swiftshader|swrast|llvmpipe|lavapipe|libvk_swiftshader', re.I)
ATTACH = re.compile(r'->\s+wl_surface[#@]\d+\.attach\((?:wl_buffer|object)')
COMMIT = re.compile(r'->\s+wl_surface[#@]\d+\.commit\(\)')
PRESENTED = re.compile(r'wp_presentation_feedback[#@]\d+\.presented\(')


def children_map():
    kids = {}
    for entry in Path('/proc').iterdir():
        if entry.name.isdecimal():
            try:
                stat = (entry / 'stat').read_text()
            except OSError:
                continue
            kids.setdefault(int(stat[stat.rindex(')') + 2:].split()[1]), []).append(int(entry.name))
    return kids


def tree(roots):
    kids = children_map()
    seen, stack = [], list(roots)
    while stack:
        pid = stack.pop()
        seen.append(pid)
        stack += kids.get(pid, [])
    return seen


def ticks(path):
    stat = path.read_text()
    fields = stat[stat.rindex(')') + 2:].split()
    return int(fields[11]) + int(fields[12]), int(fields[19])


def snapshot(roots):
    procs, threads, clients = {}, {}, {}
    pss = 0
    for pid in tree(roots):
        base = Path(f'/proc/{pid}')
        try:
            cpu, start = ticks(base / 'stat')
            procs[(pid, start)] = cpu
            rollup = (base / 'smaps_rollup').read_text()
            match = re.search(r'^Pss:\s+(\d+)', rollup, re.M)
            pss += int(match[1]) if match else 0
            for task in (base / 'task').iterdir():
                try:
                    if (task / 'comm').read_text().strip() == 'VizCompositorTh':
                        tcpu, tstart = ticks(task / 'stat')
                        threads[(pid, int(task.name), tstart)] = tcpu
                except OSError:
                    continue
            for fd in (base / 'fdinfo').iterdir():
                try:
                    text = fd.read_text()
                except OSError:
                    continue
                if 'drm-client-id' in text:
                    values = dict(l.split(':', 1) for l in text.splitlines() if ':' in l)
                    key = values.get('drm-pdev', '').strip() + ':' + values['drm-client-id'].strip()
                    clients[key] = {k: v.strip() for k, v in values.items() if k.startswith('drm-')}
        except OSError:
            continue
    return {'t': time.monotonic(), 'procs': procs, 'threads': threads, 'clients': clients,
            'pss_kib': pss}


def gpu_process_check(roots):
    found = []
    for pid in tree(roots):
        base = Path(f'/proc/{pid}')
        try:
            argv = (base / 'cmdline').read_bytes().split(b'\0')
            if b'--type=gpu-process' not in argv:
                continue
            drivers = set()
            for fd in (base / 'fdinfo').iterdir():
                try:
                    text = fd.read_text()
                except OSError:
                    continue
                match = re.search(r'^drm-driver:\s+(\S+)', text, re.M)
                if match:
                    drivers.add(match[1])
            maps = (base / 'maps').read_bytes()
            software = sorted({m.decode() for m in SOFTWARE.findall(maps)})
            switches = [a.decode(errors='replace') for a in argv
                        if re.match(rb'--(use-gl|use-angle|disable-gpu|enable-unsafe-swiftshader|use-vulkan|enable-features|ozone-platform)', a)]
            found.append({'pid': pid, 'drm_drivers': sorted(drivers), 'software_mapped': software,
                          'switches': switches,
                          'hardware': bool(drivers & {'i915', 'xe', 'amdgpu', 'nouveau', 'nvidia-drm'}) and not software})
        except OSError:
            continue
    return found


def delta(a, b):
    dt = b['t'] - a['t']
    common = a['procs'].keys() & b['procs'].keys()
    cpu = sum(b['procs'][k] - a['procs'][k] for k in common) / CLK / dt * 100
    viz = {}
    for k in a['threads'].keys() & b['threads'].keys():
        viz[k[0]] = viz.get(k[0], 0) + (b['threads'][k] - a['threads'][k]) / CLK / dt * 100
    busy = {}
    for key in a['clients'].keys() & b['clients'].keys():
        for name, value in b['clients'][key].items():
            if name.startswith('drm-engine-') and name in a['clients'][key]:
                d = int(value.split()[0]) - int(a['clients'][key][name].split()[0])
                busy[name] = busy.get(name, 0) + d / 1e9 / dt * 100
    return {'cpu_pct': cpu, 'viz_pct': sum(viz.values()), 'viz_by_pid': viz, 'gpu_busy_pct': busy,
            'processes_at_both_ends': len(common), 'processes_start': len(a['procs']),
            'processes_end': len(b['procs'])}


def trace_rates(path, start, end, seconds):
    window = path.read_bytes()[start:end].decode(errors='replace')
    return {'attach_per_s': len(ATTACH.findall(window)) / seconds,
            'commit_per_s': len(COMMIT.findall(window)) / seconds,
            'presented_per_s': len(PRESENTED.findall(window)) / seconds}


def run(label, bindir, scene, args, out, env):
    project = WORKSHOP / SCENES[scene]
    procs, traces = [], {}
    tag = f'{scene}-{label}-{time.strftime("%H%M%S")}'
    try:
        for output in OUTPUTS:
            traces[output] = out / f'{tag}-{output}.log'
            with traces[output].open('wb') as log:
                procs.append(subprocess.Popen(
                    [str(bindir / 'wallarium'), 'background', str(project), '--monitor', output,
                     '--duration', str(args.warmup + args.measure + 15), '--fps', '30', '--mute',
                     '--presentation-mode', 'source', '--web-helper', str(bindir / 'wlr-cef-helper'),
                     '--web-runtime', str(args.cef_runtime)],
                    env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                    start_new_session=True))
        roots = [p.pid for p in procs]
        time.sleep(args.warmup + 3)
        dead = [p.returncode for p in procs if p.poll() is not None]
        if dead:
            raise RuntimeError(f'{tag}: engine exited before the window ({dead}); see {out}')
        offsets0 = {o: t.stat().st_size for o, t in traces.items()}
        first = snapshot(roots)
        gpu_check = gpu_process_check(roots)
        series = []
        prev = first
        for _ in range(args.measure):
            time.sleep(max(0.0, 1.0 - (time.monotonic() - prev['t'])))
            cur = snapshot(roots)
            series.append(cur['pss_kib'])
            prev = cur
        last = prev
        offsets1 = {o: t.stat().st_size for o, t in traces.items()}
        seconds = last['t'] - first['t']
        row = {'scene': scene, 'build': label, 'bin_dir': str(bindir), 'tag': tag, 'seconds': seconds,
               **delta(first, last), 'pss_mib_median': statistics.median(series) / 1024,
               'fps': {o: trace_rates(traces[o], offsets0[o], offsets1[o], seconds) for o in OUTPUTS},
               'gpu_process': gpu_check,
               'hardware': bool(gpu_check) and all(g['hardware'] for g in gpu_check)}
        row['viz_by_pid'] = {str(k): v for k, v in row['viz_by_pid'].items()}
        return row
    finally:
        for p in procs:                       # our own PIDs only (process groups we created)
            if p.poll() is None:
                os.killpg(p.pid, signal.SIGTERM)
        for p in procs:
            try:
                p.wait(timeout=15)
            except subprocess.TimeoutExpired:
                os.killpg(p.pid, signal.SIGKILL)
                p.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--before', type=Path, required=True)
    parser.add_argument('--after', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--scenes', default='clock,webgl')
    parser.add_argument('--order', default='ABBA')
    parser.add_argument('--warmup', type=int, default=10)
    parser.add_argument('--measure', type=int, default=20)
    parser.add_argument('--cef-runtime', type=Path,
                        default=Path.home() / '.local/share/wallarium/runtime/cef135-135.0.17')
    parser.add_argument('--smoke', action='store_true')
    args = parser.parse_args()
    if args.smoke:
        args.order, args.warmup, args.measure = 'AB', 0, 5
    bins = {'A': args.before.resolve(), 'B': args.after.resolve()}
    for d in bins.values():
        for name in ('wallarium', 'wlr-cef-helper'):
            if not (d / name).is_file():
                sys.exit(f'missing {d / name}')
    if not args.smoke:
        ws = json.loads(subprocess.check_output(['niri', 'msg', '-j', 'workspaces'], timeout=3))
        busy = [w['output'] for w in ws if w['is_active'] and w['output'] in OUTPUTS and w['active_window_id']]
        if busy:
            sys.exit(f'active workspaces with windows on {busy}: show empty ones first')
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    real = os.environ['XDG_RUNTIME_DIR']
    wayland = os.environ['WAYLAND_DISPLAY']
    runtime = tempfile.mkdtemp(prefix='wlr-cef-ab.')
    for name in ('systemd', 'bus'):  # CEF helpers start `systemd-run --user` scopes
        if os.path.exists(os.path.join(real, name)):
            os.symlink(os.path.join(real, name), os.path.join(runtime, name))
    env = dict(os.environ, XDG_RUNTIME_DIR=runtime, PULSE_SERVER='unix:/nonexistent',
               WAYLAND_DISPLAY=wayland if wayland.startswith('/') else os.path.join(real, wayland),
               WAYLAND_DEBUG='client')
    env.setdefault('DBUS_SESSION_BUS_ADDRESS', f'unix:path={real}/bus')
    meta = {'before': str(bins['A']), 'after': str(bins['B']), 'order': args.order,
            'warmup': args.warmup, 'measure': args.measure, 'cef_runtime': str(args.cef_runtime),
            'sha256': {k: subprocess.check_output(['sha256sum', str(v / 'wallarium'), str(v / 'wlr-cef-helper')],
                                                  text=True).split('\n') for k, v in bins.items()},
            'loadavg': Path('/proc/loadavg').read_text().strip()}
    (out / 'meta.json').write_text(json.dumps(meta, indent=2))
    try:
        for scene in args.scenes.split(','):
            for label in args.order:
                row = run({'A': 'before', 'B': 'after'}[label], bins[label], scene, args, out, env)
                with (out / 'rows.jsonl').open('a') as stream:
                    stream.write(json.dumps(row) + '\n')
                fps = ', '.join(f'{o} {v["attach_per_s"]:.1f}/{v["presented_per_s"]:.1f}' for o, v in row['fps'].items())
                print(f'{scene} {row["build"]}: tree {row["cpu_pct"]:.1f}%, VizCompositorTh {row["viz_pct"]:.1f}%, '
                      f'buffers/presented per s: {fps}, hardware={row["hardware"]}, '
                      f'gpu={ {k: round(v, 1) for k, v in row["gpu_busy_pct"].items() if v} }, '
                      f'PSS {row["pss_mib_median"]:.0f} MiB', flush=True)
    finally:
        shutil.rmtree(runtime, ignore_errors=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
