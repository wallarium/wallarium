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
  - hardware check of the CEF GPU process (`process_type` gpu-process): its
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
ATTACH = re.compile(r'->\s+(wl_surface)[#@](\d+)\.attach\((?:wl_buffer|object)')
COMMIT = re.compile(r'->\s+(wl_surface)[#@](\d+)\.commit\(\)')
FEEDBACK = re.compile(r'->\s+wp_presentation[#@]\d+\.feedback\(wl_surface[#@](\d+), '
                      r'new id wp_presentation_feedback[#@](\d+)\)')
PRESENTED = re.compile(r'wp_presentation_feedback[#@](\d+)\.presented\(')
CREATED = re.compile(r'->\s+wl_compositor[#@]\d+\.create_surface\(new id wl_surface[#@](\d+)\)')
DESTROYED = re.compile(r'->\s+wl_surface[#@](\d+)\.destroy\(\)')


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


def read_process(pid):
    """(cpu ticks, start time, Pss KiB, SwapPss KiB) of `pid` from /proc.

    Raises OSError when the process is gone; Pss and SwapPss are None when its
    smaps_rollup cannot be read.
    """
    base = Path(f'/proc/{pid}')
    cpu, start = ticks(base / 'stat')
    try:
        rollup = (base / 'smaps_rollup').read_text()
    except OSError:
        return cpu, start, None, None
    pss, swap = (re.search(rf'^{key}:\s+(\d+)', rollup, re.M) for key in ('Pss', 'SwapPss'))
    if not pss:
        return cpu, start, None, None
    return cpu, start, int(pss[1]), int(swap[1]) if swap else 0


def engine_argv(bindir, project, outputs, duration, cef_runtime, *, shared, measurement=None):
    """Command line of one muted Web engine with a 30 FPS cap on every output of `outputs`.

    `shared=False`: an independent `wallarium background --monitor OUT` on its
    one output; `shared=True`: one Shared source on all of them, `wallarium
    mirror-background --screen OUT@30 ...`. `measurement=(start_ns, end_ns,
    binding)`: the Shared engine reports the presents of each output in that
    CLOCK_MONOTONIC window (`--measurement START_NS:END_NS
    --measurement-source-binding SHA256`, read back by `engine_window`); an
    independent engine has no such window.
    """
    if not shared and len(outputs) != 1:
        raise ValueError(f'an independent engine shows one output, not {outputs}')
    if not shared and measurement is not None:
        raise ValueError('an independent engine has no engine window')
    if shared:
        targets = [a for output in outputs for a in ('--screen', f'{output}@30')]
        command, cap = 'mirror-background', []
    else:
        targets, command, cap = ['--monitor', outputs[0]], 'background', ['--fps', '30']
    window = []
    if measurement is not None:
        start, end, binding = measurement
        window = ['--measurement', f'{start}:{end}', '--measurement-source-binding', binding]
    return [str(bindir / 'wallarium'), command, str(project), *targets,
            '--duration', str(duration), *cap, *window, '--mute', '--presentation-mode', 'source',
            '--web-helper', str(bindir / 'wlr-cef-helper'), '--web-runtime', str(cef_runtime)]


def engine_window(path):
    """The window a Shared engine measured, from its log (trace and stdout in one file).

    Reads the `shared-mirror-measurement` event of phase `end`:
    `{'status', 'span_s', 'outputs': [{'index', 'presented', 'per_s'}]}`, the
    presents (successful present returns, not scanout) of each output between
    the window's endpoints. None while the engine has not reported the end;
    ValueError naming the first fault when its status is UNKNOWN.
    """
    for raw in Path(path).read_bytes().splitlines():
        if not raw.startswith(b'{') or b'"shared-mirror-measurement"' not in raw:
            continue
        try:
            event = json.loads(raw)
        except ValueError:
            continue
        if event.get('event') != 'shared-mirror-measurement' or event.get('phase') != 'end':
            continue
        if event['status'] == 'UNKNOWN':
            raise ValueError(f'engine window UNKNOWN, first fault {event["loss"]["first_fault"]}')
        window = event['window']
        span = window['span_ns']
        return {'status': event['status'], 'span_s': None if span is None else span / 1e9,
                'outputs': window['outputs']}
    return None


def start_engine(argv, env, log):
    """Start one engine in its own session, stdout and stderr to the file `log`."""
    with Path(log).open('wb') as stream:
        return subprocess.Popen(argv, env=env, stdin=subprocess.DEVNULL, stdout=stream,
                                stderr=subprocess.STDOUT, start_new_session=True)


def stop_engines(procs, known=(), timeout=15):
    """Stop our engines and everything they started, by PID only; returns PIDs that needed SIGKILL.

    The CEF helper runs in a session of its own (bwrap --new-session), so a
    process-group signal does not reach it. Descendants are recorded as (PID,
    start time) before the engines are signalled, together with `known` (seen
    while sampling, in case an engine died earlier and they were reparented);
    after the engines exit, any of them still alive gets SIGTERM, then SIGKILL
    after `timeout` s. A PID whose start time changed is not ours any more.
    """
    recorded = set(known)
    for pid in tree([p.pid for p in procs if p.poll() is None]):
        try:
            recorded.add((pid, read_process(pid)[1]))
        except OSError:
            pass
    for p in procs:
        if p.poll() is None:
            p.terminate()
    deadline = time.monotonic() + timeout
    for p in procs:
        try:
            p.wait(timeout=max(0.1, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()

    def alive():
        left = []
        for pid, start in recorded:
            try:
                if read_process(pid)[1] == start:
                    left.append(pid)
            except (OSError, ValueError, IndexError):
                pass
        return left

    def signal_all(pids, sig):
        for pid in pids:
            try:
                os.kill(pid, sig)
            except ProcessLookupError:
                pass
    left = alive()
    signal_all(left, signal.SIGTERM)
    deadline = time.monotonic() + timeout
    while left and time.monotonic() < deadline:
        time.sleep(0.2)
        left = alive()
    signal_all(left, signal.SIGKILL)
    return left


def snapshot(roots):
    procs, threads, clients = {}, {}, {}
    pss = 0
    for pid in tree(roots):
        base = Path(f'/proc/{pid}')
        try:
            cpu, start, process_pss, _ = read_process(pid)
            procs[(pid, start)] = cpu
            pss += process_pss or 0
            for task in (base / 'task').iterdir():
                try:
                    if (task / 'comm').read_text().strip() == 'VizCompositorTh':
                        tcpu, tstart = ticks(task / 'stat')
                        threads[(pid, int(task.name), tstart)] = tcpu
                except OSError:
                    continue
            clients.update(drm_clients(pid))
        except OSError:
            continue
    return {'t': time.monotonic(), 'procs': procs, 'threads': threads, 'clients': clients,
            'pss_kib': pss}


def drm_clients(pid):
    """DRM clients `pid` has open, by `pdev:client-id`: their `drm-*` fdinfo keys.

    A client shared by several descriptors (or processes) has one key, so
    merging the maps of several processes counts it once.
    """
    clients = {}
    for fd in Path(f'/proc/{pid}/fdinfo').iterdir():
        try:
            text = fd.read_text()
        except OSError:
            continue
        if 'drm-client-id' in text:
            values = dict(l.split(':', 1) for l in text.splitlines() if ':' in l)
            key = values.get('drm-pdev', '').strip() + ':' + values['drm-client-id'].strip()
            clients[key] = {k: v.strip() for k, v in values.items() if k.startswith('drm-')}
    return clients


def engine_busy(a, b, seconds):
    """Busy % of each `drm-engine-*` over `seconds`, summed over the clients in both maps."""
    busy = {}
    for key in a.keys() & b.keys():
        for name, value in b[key].items():
            if name.startswith('drm-engine-') and name in a[key]:
                d = int(value.split()[0]) - int(a[key][name].split()[0])
                busy[name] = busy.get(name, 0) + d / 1e9 / seconds * 100
    return busy


def flag(argv, name):
    """Value of `--name=VALUE` in a decoded argv, or None."""
    return next((a.split('=', 1)[1] for a in argv if a.startswith(f'--{name}=')), None)


def argv_of(pid):
    return [a.decode(errors='replace')
            for a in Path(f'/proc/{pid}/cmdline').read_bytes().split(b'\0') if a]


def parent_of(pid):
    stat = Path(f'/proc/{pid}/stat').read_text()
    return int(stat[stat.rindex(')') + 2:].split()[1])


def process_type(pid, argv):
    """Chromium process type of `pid` with command line `argv`, None for a browser or non-CEF process.

    A process forked by a zygote keeps the zygote's command line (the helper does
    not retitle it), so `--type=zygote` alone does not say what it is. A zygote's
    first fork is the zygote proper (inside the PID namespace) and runs no child
    IO thread; every forked child process does (`Chrome_ChildIOT`). Among those,
    the GPU process alone runs `GpuWatchdog` and a renderer alone runs the
    `Compositor` thread; anything else forked is `zygote-child`.
    """
    kind = flag(argv, 'type')
    if kind != 'zygote':
        return kind
    if flag(argv_of(parent_of(pid)), 'type') != 'zygote':
        return 'zygote'
    threads = set()
    for task in Path(f'/proc/{pid}/task').iterdir():
        try:
            threads.add((task / 'comm').read_text().strip())
        except OSError:
            continue
    if 'Chrome_ChildIOT' not in threads:
        return 'zygote'
    if 'GpuWatchdog' in threads:
        return 'gpu-process'
    if 'Compositor' in threads:
        return 'renderer'
    return 'zygote-child'


GPU_SWITCH = re.compile(r'--(use-gl|use-angle|disable-gpu|enable-unsafe-swiftshader|use-vulkan|'
                        r'enable-features|ozone-platform)')
HARDWARE_DRIVERS = {'i915', 'xe', 'amdgpu', 'nouveau', 'nvidia-drm', 'nvidia'}


def gpu_drivers(pid):
    """(drivers, GPU device paths) of the descriptors `pid` has open.

    Drivers are the DRM fdinfo `drm-driver` values plus `nvidia` when a
    /dev/nvidiaN device is open (the proprietary driver's render node fdinfo
    names no driver).
    """
    base = Path(f'/proc/{pid}')
    drivers, devices = set(), set()
    for fd in (base / 'fdinfo').iterdir():
        try:
            text = fd.read_text()
            target = os.readlink(base / 'fd' / fd.name)
        except OSError:
            continue
        match = re.search(r'^drm-driver:\s+(\S+)', text, re.M)
        if match:
            drivers.add(match[1])
        if target.startswith(('/dev/dri/', '/dev/nvidia')):
            devices.add(target)
        if re.fullmatch(r'/dev/nvidia\d+', target):
            drivers.add('nvidia')
    return drivers, devices


def gpu_process_check(roots):
    """Hardware check of every CEF GPU process in the trees of `roots`.

    Drivers are those of `gpu_drivers`. GL/ANGLE switches are the process's own, or for a
    zygote fork (which keeps the zygote's command line) the browser's, which
    are the ones the GPU process was configured with.
    """
    found = []
    for pid in tree(roots):
        base = Path(f'/proc/{pid}')
        try:
            argv = argv_of(pid)
            if process_type(pid, argv) != 'gpu-process':
                continue
            drivers, devices = gpu_drivers(pid)
            maps = (base / 'maps').read_bytes()
            software = sorted({m.decode() for m in SOFTWARE.findall(maps)})
            source, owner = 'own', pid
            while flag(argv_of(owner), 'type') is not None:
                owner = parent_of(owner)
            if owner != pid:
                source = f'browser {owner}'
            switches = [a for a in argv_of(owner) if GPU_SWITCH.match(a)]
            found.append({'pid': pid, 'drm_drivers': sorted(drivers), 'devices': sorted(devices),
                          'software_mapped': software, 'switches': switches,
                          'switches_from': source,
                          'hardware': bool(drivers & HARDWARE_DRIVERS) and not software})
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
    busy = engine_busy(a['clients'], b['clients'], dt)
    return {'cpu_pct': cpu, 'viz_pct': sum(viz.values()), 'viz_by_pid': viz, 'gpu_busy_pct': busy,
            'processes_at_both_ends': len(common), 'processes_start': len(a['procs']),
            'processes_end': len(b['procs'])}


def trace_rates(path, start, end, seconds):
    """Frames per second in the bytes [start, end) of a WAYLAND_DEBUG=client trace.

    Totals and, under `surfaces`, per `wl_surface#S`: buffers attached, commits
    and presented feedback. A feedback belongs to the surface named in the
    `wp_presentation.feedback` request that created it; the compositor reuses
    feedback ids, so the trace is read in order from its start and each event
    goes to the latest request with its id.

    Object ids are per Wayland connection and the trace does not say which
    connection a line belongs to. An engine that shows each output through a
    connection of its own (the Shared host does) creates the same
    `wl_surface#S` on each, and their lines cannot be told apart: such an
    entry sums those surfaces, and its `connections` says how many surfaces
    with that id were alive at once (1 when the id is unambiguous).
    """
    surfaces = {}
    owner = {}
    alive = {}

    def count(surface, key):
        entry = surfaces.setdefault(f'wl_surface#{surface}', dict.fromkeys(
            ('attach_per_s', 'commit_per_s', 'presented_per_s'), 0) | {'connections': 1})
        entry[key] += 1 / seconds
        entry['connections'] = max(entry['connections'], alive.get(surface, 0))

    offset = 0
    for raw in path.read_bytes()[:end].splitlines(keepends=True):
        inside = offset >= start
        offset += len(raw)
        line = raw.decode(errors='replace')
        if match := CREATED.search(line):
            alive[match[1]] = alive.get(match[1], 0) + 1
        elif match := DESTROYED.search(line):
            alive[match[1]] = max(0, alive.get(match[1], 0) - 1)
        elif match := FEEDBACK.search(line):
            owner[match[2]] = match[1]
        elif not inside:
            continue
        elif match := ATTACH.search(line):
            count(match[2], 'attach_per_s')
        elif match := COMMIT.search(line):
            count(match[2], 'commit_per_s')
        elif (match := PRESENTED.search(line)) and match[1] in owner:
            count(owner[match[1]], 'presented_per_s')
    surfaces = dict(sorted(surfaces.items()))
    return {key: sum(s[key] for s in surfaces.values())
            for key in ('attach_per_s', 'commit_per_s', 'presented_per_s')} | {'surfaces': surfaces}


def parse_pmon(text):
    """Rows of `nvidia-smi pmon -s um` by PID: [{sm_pct, mem_pct, fb_mib}] in sample order.

    Columns are found by the `# gpu pid ...` header (they differ between driver
    versions); `-` (idle in that sample) is 0, a row without a PID is skipped.
    """
    rows, columns = {}, None
    for line in text.splitlines():
        fields = line.split()
        if not fields:
            continue
        if fields[0] == '#':
            if 'pid' in fields:
                columns = {name: i - 1 for i, name in enumerate(fields)}
            continue
        if columns is None or not fields[columns['pid']].isdecimal():
            continue

        def value(name):
            cell = fields[columns[name]]
            return 0.0 if cell == '-' else float(cell)
        rows.setdefault(int(fields[columns['pid']]), []).append(
            {'sm_pct': value('sm'), 'mem_pct': value('mem'), 'fb_mib': value('fb')})
    return rows


def pmon_medians(rows, pids):
    """Median SM %, memory bandwidth % and framebuffer MiB of each of `pids` seen by pmon."""
    return {pid: {key: statistics.median(r[key] for r in rows[pid])
                  for key in ('sm_pct', 'mem_pct', 'fb_mib')} | {'samples': len(rows[pid])}
            for pid in pids if pid in rows}


def gpu_by_pid(pids, seconds):
    """GPU use of each of `pids` over the next `seconds` s (blocks for that long).

    With the proprietary NVIDIA driver open in any of them (as `gpu_drivers`
    sees it) the source is `nvidia-smi pmon -s um`, once a second: median SM %,
    memory bandwidth % and framebuffer MiB per PID. Otherwise `drm-engine-*`
    fdinfo deltas per PID, each DRM client counted once (with the first PID
    that has it open). Returns {'source': ..., 'pids': {pid: {...}}} or
    {'unavailable': reason}.
    """
    drivers = set()
    for pid in pids:
        try:
            drivers |= gpu_drivers(pid)[0]
        except OSError:
            continue
    if 'nvidia' in drivers:
        try:
            done = subprocess.run(['nvidia-smi', 'pmon', '-s', 'um', '-d', '1', '-c', str(seconds)],
                                  capture_output=True, text=True, timeout=seconds + 15)
        except (OSError, subprocess.TimeoutExpired) as error:
            return {'unavailable': f'nvidia-smi pmon: {error}'}
        if done.returncode != 0:
            return {'unavailable': f'nvidia-smi pmon exited {done.returncode}: {done.stderr.strip()}'}
        return {'source': 'nvidia-smi', 'pids': pmon_medians(parse_pmon(done.stdout), pids)}

    def clients():
        owned, taken = {}, set()
        for pid in pids:
            try:
                found = drm_clients(pid)
            except OSError:
                continue
            owned[pid] = {k: v for k, v in found.items() if k not in taken}
            taken |= found.keys()
        return owned
    t0, first = time.monotonic(), clients()
    time.sleep(seconds)
    t1, last = time.monotonic(), clients()
    found = {pid: {'engine_pct': engine_busy(first[pid], last[pid], t1 - t0)}
             for pid in first.keys() & last.keys()}
    found = {pid: v for pid, v in found.items() if v['engine_pct']}
    if not found:
        return {'unavailable': 'no DRM client with drm-engine-* fdinfo in these processes'}
    return {'source': 'drm-fdinfo', 'pids': found}


def run(label, bindir, scene, args, out, env):
    project = WORKSHOP / SCENES[scene]
    procs, traces = [], {}
    tag = f'{scene}-{label}-{time.strftime("%H%M%S")}'
    try:
        for output in OUTPUTS:
            traces[output] = out / f'{tag}-{output}.log'
            procs.append(start_engine(
                engine_argv(bindir, project, [output], args.warmup + args.measure + 15, args.cef_runtime,
                            shared=False),
                env, traces[output]))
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
        stop_engines(procs)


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
