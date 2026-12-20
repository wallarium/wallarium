#!/usr/bin/python3
"""Price of Web wallpapers by CEF process role, on a headless KWin.

Answers what a second CEF instance costs, which part of it a shared instance
saves, and what one Web wallpaper costs on one and on two outputs through one
Shared source. Each scenario starts a private headless KWin
(`tools/headless_kwin.py`); no manager. Independent scenarios start one
`wallarium background PROJECT --monitor OUT --fps 30 --mute
--presentation-mode source --web-helper BUILD/wlr-cef-helper --web-runtime RT`
per output; shared-* scenarios start one engine for all outputs,
`wallarium mirror-background PROJECT --screen OUT@30 [--screen OUT@30] ...`
with the same flags (one browser, a view per distinct output viewport).
Scenarios:

  one        one output 2560x1440, scale 1;
  same       two outputs 2560x1440, scale 1;
  different  Virtual-0 2880x1800 at scale 1.25 (2304x1440 logical) and
             Virtual-1 2560x1440 at scale 1 (mode and scale set through
             kscreen-doctor on the same KWin);
  shared-one, shared-same, shared-different
             the same layouts, one Shared engine.

The measurement window is chosen before the engines start: in CLOCK_MONOTONIC,
START = now + --warmup s and END = START + --measure s. From START the tool
samples once a second until END. Per engine instance and per role:
  - CPU % of one core: utime+stime deltas of processes alive at both ends of
    the window (processes that came or went inside it are counted separately);
  - PSS and SwapPss: /proc/PID/smaps_rollup summed per role in every sample,
    median over the samples (SwapPss is the part held in swap, not in PSS).
Roles: worker (the wallarium process), wrapper (bwrap, systemd-run, the
helper's --caps-bootstrap launcher), browser (wlr-cef-helper without --type=),
gpu-process, renderer, zygote, zygote-child, utility:<--utility-sub-type>, and
other:<executable> for anything else. Zygote forks keep the zygote's command
line; their type comes from tools/cef_ab.py `process_type`.
  - GPU per role and in total, over the same window (tools/cef_ab.py
    `gpu_by_pid`): with the proprietary NVIDIA driver `nvidia-smi pmon`
    medians per PID (SM %, memory bandwidth %, framebuffer MiB), otherwise
    `drm-engine-*` busy % from DRM fdinfo; the instance's `gpu` names the
    source or why there is none.
The CEF GPU process is checked for a hardware path as in tools/cef_ab.py, and
frames are counted in the engine's WAYLAND_DEBUG=client trace over the window,
in total and per wl_surface id (`fps.surfaces`). The trace names no
connection: a Shared engine shows each output through a Wayland connection of
its own, its surfaces get the same id, and one entry then sums them
(`connections` > 1). A Shared engine therefore counts its outputs itself: it
gets the same window (`--measurement START:END`, bound to the sha256 of
`wallarium`) and reports, at the first read after END, the successful
present returns (not scanout) of each output between its endpoints. After
the window the tool waits up to 5 s for that report (tools/cef_ab.py
`engine_window`): `fps.outputs` holds each output's `presented_per_s` by the
output name of its --screen, `fps.engine_presented_per_s` their sum and
`fps.trace_presented_per_s` the trace's sum next to it, a cross-check (the
trace counts wp_presentation_feedback.presented). A missing report or an
UNKNOWN one fails the run with `FAIL: engine window ...` after its result is
written.

Every instance must have exactly one `browser` process, in its own resource
scope: the last component of its /proc/PID/cgroup is `wlr-web-<32 hex>.scope`
(`browser_scope` of the instance). Otherwise the run prints `FAIL: an
instance needs exactly one browser, in a wlr-web scope` after writing its
result and exits non-zero.

Isolation: private XDG tree and XDG_RUNTIME_DIR with KWin's socket in it,
absolute WAYLAND_DISPLAY, no PULSE_SERVER, --mute. Only the user manager's
`systemd` and `bus` entries are linked in, for the browser's resource scope;
the engine reaches the bus as `unix:path=<private runtime>/bus`, and no
variable naming the live runtime directory reaches it.
Processes are stopped by their own PIDs (SIGTERM, SIGKILL after a deadline).

Writes OUT/result.json, OUT/commands.txt and one trace log per engine
(`OUT.log`, or `OUT+OUT.log` for a Shared engine).

--compare BASE TEST [BASE TEST ...] reads the result.json of finished runs
in pairs, without KWin: the medians over the BASE runs and over the TEST runs
(repeats of one scenario) per role and in total, `cpu_ratio`, `pss_ratio`
and, when both have it, `gpu_sm_ratio` (TEST / BASE), and presented/s of
every TEST output over the median of all BASE outputs. An output's rate is
the engine window's `fps.outputs` where the instance has one, otherwise its
trace surface's. A trace entry over several same-id surfaces (`connections`
> 1) is no surface's rate: it is reported as `mean_of_surfaces` with its
surface count and gets no ratio; so does a TEST rate from another source
than the BASE rates (engine window against trace), with `ratio_reason`
naming both. JSON goes to stdout, a line per role and per output to stderr.

usage:
  python3 -I tools/cef_roles.py --build DIR --cef-runtime DIR --project DIR
         --scenario NAME --out DIR [--warmup 20] [--measure 30]
  python3 -I tools/cef_roles.py --compare BASE_DIR TEST_DIR [BASE_DIR2 TEST_DIR2 ...]
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from cef_ab import (  # noqa: E402
    CLK, argv_of, engine_argv, engine_window, flag, gpu_by_pid, gpu_process_check, parent_of,
    process_type, read_process, start_engine, stop_engines, trace_rates, tree)
import headless_kwin  # noqa: E402

BASE = (2560, 1440)
DIFFERENT = {'Virtual-0': {'mode': (2880, 1800), 'scale': 1.25}, 'Virtual-1': {'position': (2304, 0)}}
SCENARIOS = {
    'one': {'outputs': 1, 'layout': {}, 'shared': False},
    'same': {'outputs': 2, 'layout': {}, 'shared': False},
    'different': {'outputs': 2, 'layout': DIFFERENT, 'shared': False},
    'shared-one': {'outputs': 1, 'layout': {}, 'shared': True},
    'shared-same': {'outputs': 2, 'layout': {}, 'shared': True},
    'shared-different': {'outputs': 2, 'layout': DIFFERENT, 'shared': True},
}
WRAPPERS = {'bwrap', 'systemd-run'}
STOP_SECONDS = 15
WINDOW_REPORT_NS = 5 * 10**9
WEB_SCOPE = re.compile(r'wlr-web-[0-9a-f]{32}\.scope')


def engine_groups(scenario, outputs):
    """Outputs of each engine of `scenario`: all in one Shared engine, or one engine per output."""
    return [list(outputs)] if SCENARIOS[scenario]['shared'] else [[o] for o in outputs]


def engine_env(environ, xdg, socket, live):
    """Environment of an engine on the private KWin: nothing that leads to the live desktop.

    Live display and bus endpoints, PULSE_SERVER and every variable that names
    the live runtime directory `live` are dropped; the session bus is the
    private runtime's `bus` link to the user manager's bus.
    """
    runtime = Path(xdg['XDG_RUNTIME_DIR'])
    kept = {k: v for k, v in environ.items()
            if k not in headless_kwin.LIVE_ENDPOINTS and k != 'PULSE_SERVER' and live not in v}
    return kept | xdg | {'WAYLAND_DISPLAY': str(runtime / socket), 'WAYLAND_DEBUG': 'client',
                         'DBUS_SESSION_BUS_ADDRESS': f'unix:path={runtime / "bus"}'}


def browser_scope(cgroup):
    """The `wlr-web-<32 hex>.scope` unit a process is in, from its /proc/PID/cgroup, or None.

    Only the last component of the unified (`0::`) path counts: a process in a
    child cgroup of the scope, or in any other unit, is not in it.
    """
    lines = cgroup.splitlines()
    path = next((l[3:] for l in lines if l.startswith('0::')), lines[-1] if lines else '')
    unit = path.rstrip('/').rsplit('/', 1)[-1]
    return unit if WEB_SCOPE.fullmatch(unit) else None


def browser_scopes(rows):
    """Scope of every `browser` process of an inventory."""
    found = []
    for row in rows:
        if row['role'] != 'browser':
            continue
        try:
            cgroup = Path(f'/proc/{row["pid"]}/cgroup').read_text()
        except OSError as error:
            cgroup = f'unreadable: {error}'
        found.append({'pid': row['pid'], 'cgroup': cgroup.strip(), 'unit': browser_scope(cgroup)})
    return found


def gpu_roles(gpu, summary, series):
    """Adds the GPU use of `gpu_by_pid` to `summary`: per role and in total, summed over PIDs.

    A PID takes the role it has in `series`. NVIDIA values are SM %, memory
    bandwidth % and framebuffer MiB; DRM fdinfo values are busy % per engine.
    """
    if 'unavailable' in gpu:
        summary['total']['gpu'] = {'unavailable': gpu['unavailable']}
        return
    roles = {pid: name for s in series for (pid, _), (name, _, _) in s['procs'].items()}

    def add(into, value):
        for key, amount in value.items():
            if key == 'samples':
                continue
            if isinstance(amount, dict):
                add(into.setdefault(key, {}), amount)
            else:
                into[key] = into.get(key, 0) + amount
    total = {}
    for pid, value in gpu['pids'].items():
        if pid in roles:
            add(summary['roles'][roles[pid]].setdefault('gpu', {}), value)
            add(total, value)
    summary['total']['gpu'] = total


def role(pid, argv, comm):
    """Role of one process from its command line (and, for zygote forks, its threads)."""
    exe = os.path.basename(argv[0]) if argv and argv[0] else comm
    kind = process_type(pid, argv)
    if kind == 'utility':
        return f'utility:{flag(argv, "utility-sub-type") or "?"}'
    if kind:
        return kind
    if exe in WRAPPERS or (exe == 'wlr-cef-helper' and '--caps-bootstrap' in argv):
        return 'wrapper'
    if exe == 'wallarium':
        return 'worker'
    if exe == 'wlr-cef-helper':
        return 'browser'
    return f'other:{exe}'


def sample(root):
    """One sample of an instance tree: {(pid, start): (role, cpu ticks, memory)}.

    memory is (Pss, SwapPss) in KiB from smaps_rollup, or None when unreadable;
    SwapPss shows how much of the price was pushed to swap (zram) at the time.
    """
    found = {}
    for pid in tree([root]):
        try:
            cpu, start, pss, swap = read_process(pid)
            name = role(pid, argv_of(pid), Path(f'/proc/{pid}/comm').read_text().strip())
        except OSError:
            continue
        found[(pid, start)] = (name, cpu, None if pss is None else (pss, swap))
    return {'t': time.monotonic(), 'procs': found}


def inventory(root):
    """Every process of an instance tree with its parent, role and thread names (for audit)."""
    rows = []
    for pid in tree([root]):
        base = Path(f'/proc/{pid}')
        try:
            argv = argv_of(pid)
            threads = sorted({(t / 'comm').read_text().strip() for t in (base / 'task').iterdir()})
            rows.append({'pid': pid, 'ppid': parent_of(pid),
                         'role': role(pid, argv, (base / 'comm').read_text().strip()),
                         'argv1': argv[1] if len(argv) > 1 else None, 'threads': threads})
        except OSError:
            continue
    return rows


def summarize(series):
    """Per-role CPU and median PSS and SwapPss of one instance (or of several, merged per sample)."""
    first, last = series[0], series[-1]
    seconds = last['t'] - first['t']
    roles = {}

    def entry(name):
        return roles.setdefault(name, {'cpu_pct': 0.0, 'processes': 0, 'came': 0, 'went': 0,
                                       'pss_unreadable_samples': 0})
    for s in series:
        for name, _, _ in s['procs'].values():
            entry(name)
    for key in first['procs'].keys() & last['procs'].keys():
        name, cpu0, _ = first['procs'][key]
        e = entry(name)
        e['cpu_pct'] += (last['procs'][key][1] - cpu0) / CLK / seconds * 100
        e['processes'] += 1
    for key in last['procs'].keys() - first['procs'].keys():
        entry(last['procs'][key][0])['came'] += 1
    for key in first['procs'].keys() - last['procs'].keys():
        entry(first['procs'][key][0])['went'] += 1
    totals = ([], [])
    per_role = {}
    for s in series:
        sums = {}
        for name, _, memory in s['procs'].values():
            if memory is None:
                entry(name)['pss_unreadable_samples'] += 1
                continue
            pss, swap = sums.get(name, (0, 0))
            sums[name] = (pss + memory[0], swap + memory[1])
        for name in roles:
            per_role.setdefault(name, []).append(sums.get(name, (0, 0)))
        for i in (0, 1):
            totals[i].append(sum(v[i] for v in sums.values()))
    for name, values in per_role.items():
        roles[name]['pss_mib_median'] = statistics.median(v[0] for v in values) / 1024
        roles[name]['swap_pss_mib_median'] = statistics.median(v[1] for v in values) / 1024
    return {'seconds': seconds, 'samples': len(series),
            'roles': dict(sorted(roles.items())),
            'total': {'cpu_pct': sum(r['cpu_pct'] for r in roles.values()),
                      'pss_mib_median': statistics.median(totals[0]) / 1024,
                      'swap_pss_mib_median': statistics.median(totals[1]) / 1024}}


def merge(samples):
    """Samples of several instances taken in the same tick, as one tree."""
    procs = {}
    for s in samples:
        procs.update(s['procs'])
    return {'t': max(s['t'] for s in samples), 'procs': procs}


def layout(socket, xdg):
    data = json.loads(headless_kwin.kscreen(socket, xdg, '-j'))
    return {o['name']: {'enabled': o['enabled'], 'scale': o['scale'], 'pos': o['pos'],
                        'size': next((m['size'] for m in o['modes'] if m['id'] == o['currentModeId']), None)}
            for o in data['outputs']}


def arrange(socket, xdg, wanted, commands):
    """Apply per-output modes, scales and positions; returns the layout KWin reports."""
    for name, want in wanted.items():
        if 'mode' in want:
            w, h = want['mode']
            args = [f'output.{name}.addCustomMode.{w}.{h}.60000.full']
            commands.append(['kscreen-doctor', *args])
            headless_kwin.kscreen(socket, xdg, *args)
    data = json.loads(headless_kwin.kscreen(socket, xdg, '-j'))
    args = []
    for name, want in wanted.items():
        output = next(o for o in data['outputs'] if o['name'] == name)
        if 'mode' in want:
            w, h = want['mode']
            mode = next(m['id'] for m in output['modes']
                        if (m['size']['width'], m['size']['height']) == (w, h))
            args.append(f'output.{name}.mode.{mode}')
        if 'scale' in want:
            args.append(f'output.{name}.scale.{want["scale"]}')
        if 'position' in want:
            args.append(f'output.{name}.position.{want["position"][0]},{want["position"][1]}')
    if args:
        commands.append(['kscreen-doctor', *args])
        headless_kwin.kscreen(socket, xdg, *args)
        time.sleep(1)
    shown = layout(socket, xdg)
    for name, want in wanted.items():
        got = shown[name]
        if 'mode' in want and (got['size']['width'], got['size']['height']) != want['mode']:
            raise SystemExit(f'FAIL: {name} mode {got["size"]}, wanted {want["mode"]}')
        if 'scale' in want and abs(got['scale'] - want['scale']) > 1e-6:
            raise SystemExit(f'FAIL: {name} scale {got["scale"]}, wanted {want["scale"]}')
    return shown


COMPARED = (('cpu_pct', 'cpu_ratio'), ('pss_mib_median', 'pss_ratio'), ('sm_pct', 'gpu_sm_ratio'))


def compare(pairs):
    """Medians of the BASE and of the TEST runs of `pairs` [(base dir, test dir)] and their ratios."""
    def load(dirs):
        return [json.loads(Path(d, 'result.json').read_text()) for d in dirs]
    bases, tests = load(b for b, _ in pairs), load(t for _, t in pairs)

    def metric(entry, key):
        return entry.get('gpu', {}).get(key) if key == 'sm_pct' else entry.get(key)

    def side(entries, key):
        values = [v for e in entries if e is not None and (v := metric(e, key)) is not None]
        return statistics.median(values) if values else None

    def ratios(base_entries, test_entries):
        row = {'base': {}, 'test': {}}
        for key, name in COMPARED:
            b, t = side(base_entries, key), side(test_entries, key)
            if b is None or t is None:
                continue
            row['base'][key], row['test'][key] = b, t
            row[name] = t / b if b else None
        return row
    roles = sorted({name for r in bases + tests for name in r['sum']['roles']})
    report = {'base': [str(b) for b, _ in pairs], 'test': [str(t) for _, t in pairs],
              'base_scenarios': sorted({r['scenario'] for r in bases}),
              'test_scenarios': sorted({r['scenario'] for r in tests}),
              'roles': {name: ratios([r['sum']['roles'].get(name) for r in bases],
                                     [r['sum']['roles'].get(name) for r in tests])
                        for name in roles},
              'total': ratios([r['sum']['total'] for r in bases], [r['sum']['total'] for r in tests])}
    # Presented/s of each output and where it comes from: the engine window's
    # where the instance has one, else the trace surface's. A trace entry over
    # several connections sums surfaces that share an id: it is no surface's
    # rate, only their mean, and gets no ratio. Neither does a TEST rate whose
    # source differs from the BASE rates': the engine counts present returns,
    # the trace presented feedback.
    def outputs(results):
        for r in results:
            for i in r['instances']:
                if 'outputs' in i['fps']:
                    for output, rates in i['fps']['outputs'].items():
                        yield f'{i["output"]}/{output}', rates['presented_per_s'], 1, 'engine window'
                    continue
                for surface, rates in i['fps'].get('surfaces', {}).items():
                    yield (f'{i["output"]}/{surface}', rates['presented_per_s'],
                           rates.get('connections', 1), 'trace')
    base_rates = [(rate, source) for _, rate, n, source in outputs(bases) if n == 1]
    base = statistics.median(rate for rate, _ in base_rates) if base_rates else None
    base_sources = sorted({source for _, source in base_rates})
    single, shared, sources = {}, {}, {}
    for key, rate, n, source in outputs(tests):
        if n == 1:
            single.setdefault(key, []).append(rate)
            sources.setdefault(key, set()).add(source)
        else:
            entry = shared.setdefault(key, {'means': [], 'surfaces': n})
            entry['means'].append(rate / n)
            entry['surfaces'] = max(entry['surfaces'], n)
    single = {k: statistics.median(v) for k, v in sorted(single.items())}
    mean = {k: {'mean_per_s': statistics.median(v['means']), 'surfaces': v['surfaces']}
            for k, v in sorted(shared.items())}
    mixed = {k: f'base from {" and ".join(base_sources)}, test from {" and ".join(sorted(v))}'
             for k, v in sources.items() if base_rates and sorted(v) != base_sources}
    report['presented'] = {
        'base_median_per_s': base, 'base_sources': base_sources, 'test_per_s': single,
        'mean_of_surfaces': mean,
        'ratio': {k: v / base if base and k not in mixed else None for k, v in single.items()}
        | dict.fromkeys(mean),
        'ratio_reason': dict.fromkeys(mean, 'connections share ids') | mixed}
    return report


def wait_until(ns):
    """Sleep until CLOCK_MONOTONIC reads `ns`."""
    time.sleep(max(0, ns - time.monotonic_ns()) / 1e9)


def await_window(path, deadline_ns):
    """`engine_window` of the log `path`, waiting for it until CLOCK_MONOTONIC `deadline_ns`.

    Returns (window, None), or (None, why there is none).
    """
    while True:
        try:
            window = engine_window(path)
        except ValueError as error:
            return None, str(error)
        if window is not None:
            return window, None
        if time.monotonic_ns() >= deadline_ns:
            return None, 'no end phase reported'
        time.sleep(0.1)


def instance_fps(fps, outputs, window):
    """Trace rates `fps` of an instance on `outputs`, with its engine window (window, failure).

    An engine window adds `outputs` (presented and per second of each output,
    by name) and the engine's and the trace's presented/s sums side by side.
    """
    if window is None:
        return fps
    window, failure = window
    fps = fps | {'trace_presented_per_s': fps['presented_per_s']}
    if window is None:
        return fps | {'engine_window': {'failure': failure}}
    fps['engine_window'] = {'status': window['status'], 'span_s': window['span_s']}
    fps['outputs'] = {outputs[o['index']]: {'index': o['index'], 'presented': o['presented'],
                                            'presented_per_s': o['per_s']}
                      for o in window['outputs']}
    fps['engine_presented_per_s'] = sum(o['per_s'] for o in window['outputs'])
    return fps


def number(value):
    return '-' if value is None else f'{value:.3f}'


def print_comparison(report):
    for name, row in [*report['roles'].items(), ('total', report['total'])]:
        print(f'{name:36} ' + ' '.join(f'{ratio} {number(row[ratio])}'
                                       for _, ratio in COMPARED if ratio in row), file=sys.stderr)
    presented = report['presented']
    for surface, rate in presented['test_per_s'].items():
        reason = presented['ratio_reason'].get(surface)
        print(f'{surface:36} presented {rate:.1f}/s, ratio {number(presented["ratio"][surface])} '
              f'to base median {number(presented["base_median_per_s"])}/s'
              + (f' (no ratio: {reason})' if reason else ''), file=sys.stderr)
    for surface, entry in presented['mean_of_surfaces'].items():
        print(f'{surface:36} mean of {entry["surfaces"]} surfaces {entry["mean_per_s"]:.1f}/s, '
              f'no ratio: {presented["ratio_reason"][surface]}', file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--build', type=Path)
    parser.add_argument('--cef-runtime', type=Path)
    parser.add_argument('--project', type=Path)
    parser.add_argument('--scenario', choices=SCENARIOS)
    parser.add_argument('--out', type=Path)
    parser.add_argument('--warmup', type=int, default=20)
    parser.add_argument('--measure', type=int, default=30)
    parser.add_argument('--compare', type=Path, nargs='+', metavar='DIR')
    args = parser.parse_args()
    if args.compare:
        if len(args.compare) % 2:
            parser.error('--compare takes BASE_DIR TEST_DIR pairs')
        report = compare(list(zip(args.compare[::2], args.compare[1::2])))
        print(json.dumps(report, indent=2))
        print_comparison(report)
        return 0
    missing = [name for name in ('build', 'cef_runtime', 'project', 'scenario', 'out')
               if getattr(args, name) is None]
    if missing:
        parser.error('a run needs ' + ', '.join('--' + m.replace('_', '-') for m in missing))
    build = args.build.resolve()
    for name in ('wallarium', 'wlr-cef-helper'):
        if not (build / name).is_file():
            raise SystemExit(f'missing {build / name}')
    scenario = SCENARIOS[args.scenario]
    sha256 = subprocess.check_output(['sha256sum', str(build / 'wallarium'),
                                      str(build / 'wlr-cef-helper')], text=True).splitlines()
    binding = sha256[0].split()[0]
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    live = os.environ['XDG_RUNTIME_DIR']
    temp = Path(tempfile.mkdtemp(prefix='wlr-cef-roles.'))
    commands = []
    kwin = None
    procs, known = [], set()
    try:
        socket, xdg, kwin = headless_kwin.start(temp, 'roles', outputs=scenario['outputs'],
                                                width=BASE[0], height=BASE[1])
        commands.append(kwin.args)
        headless_kwin.wait_socket(socket, xdg, kwin)
        runtime = Path(xdg['XDG_RUNTIME_DIR'])
        if Path(live, 'bus').exists():   # the browser's resource scope talks to the user manager
            (runtime / 'bus').symlink_to(Path(live, 'bus'))
        shown = arrange(socket, xdg, scenario['layout'], commands)
        env = engine_env(os.environ, xdg, socket, live)
        groups = engine_groups(args.scenario, sorted(shown))
        # An engine is named by its outputs: `Virtual-0`, or `Virtual-0,Virtual-1` for a Shared one.
        names = [','.join(group) for group in groups]
        traces = {}
        start_ns = time.monotonic_ns() + args.warmup * 10**9
        end_ns = start_ns + args.measure * 10**9
        measurement = (start_ns, end_ns, binding) if scenario['shared'] else None
        for name, group in zip(names, groups):
            argv = engine_argv(build, args.project.resolve(), group,
                               args.warmup + args.measure + 20, args.cef_runtime.resolve(),
                               shared=scenario['shared'], measurement=measurement)
            commands.append(argv)
            traces[name] = out / f'{"+".join(group)}.log'
            procs.append(start_engine(argv, env, traces[name]))
        (out / 'commands.txt').write_text(''.join(shlex.join(c) + '\n' for c in commands))
        wait_until(start_ns)
        dead = {n: p.returncode for n, p in zip(names, procs) if p.poll() is not None}
        if dead:
            raise SystemExit(f'FAIL: engine exited during warm-up {dead}; see {out}')
        offsets0 = {n: t.stat().st_size for n, t in traces.items()}
        series = {n: [] for n in names}
        with ThreadPoolExecutor(1) as pool:
            gpu_use = pool.submit(gpu_by_pid, tree([p.pid for p in procs]), args.measure)
            for tick in range(args.measure + 1):
                wait_until(start_ns + tick * 10**9)
                for name, p in zip(names, procs):
                    s = sample(p.pid)
                    series[name].append(s)
                    known.update(s['procs'])
            gpu_use = gpu_use.result()
        offsets1 = {n: t.stat().st_size for n, t in traces.items()}
        dead = {n: p.returncode for n, p in zip(names, procs) if p.poll() is not None}
        if dead:
            raise SystemExit(f'FAIL: engine exited during the window {dead}; see {out}')
        gpu = {n: gpu_process_check([p.pid]) for n, p in zip(names, procs)}
        processes = {n: inventory(p.pid) for n, p in zip(names, procs)}
        scopes = {n: browser_scopes(rows) for n, rows in processes.items()}
        reported = time.monotonic_ns() + WINDOW_REPORT_NS
        windows = {n: await_window(traces[n], reported) for n in names} if measurement else {}
        instances = []
        for name, group, p in zip(names, groups, procs):
            summary = summarize(series[name])
            gpu_roles(gpu_use, summary, series[name])
            roles = summary['roles']
            missing = [r for r in ('worker', 'browser', 'gpu-process', 'renderer') if r not in roles]
            instances.append({
                'output': name, 'outputs': group,
                'layout': shown[group[0]] if len(group) == 1 else {o: shown[o] for o in group},
                'engine_pid': p.pid, **summary,
                'gpu': {k: v for k, v in gpu_use.items() if k != 'pids'},
                'missing_roles': missing,
                'browser_scope': scopes[name],
                'fps': instance_fps(trace_rates(traces[name], offsets0[name], offsets1[name],
                                                summary['seconds']), group, windows.get(name)),
                'gpu_process': gpu[name],
                'processes': processes[name],
                'hardware': bool(gpu[name]) and all(g['hardware'] for g in gpu[name])})
        merged = [merge([series[n][i] for n in names]) for i in range(len(series[names[0]]))]
        result = {
            'scenario': args.scenario, 'project': str(args.project.resolve()),
            'build': str(build), 'cef_runtime': str(args.cef_runtime.resolve()),
            'warmup_s': args.warmup, 'measure_s': args.measure,
            'sha256': sha256,
            'kwin_version': subprocess.run(['kwin_wayland', '--version'], capture_output=True,
                                           text=True).stdout.strip(),
            'cpus': os.cpu_count(), 'loadavg_start': Path('/proc/loadavg').read_text().strip(),
            'layout': shown, 'commands': [shlex.join(c) for c in commands],
            'instances': instances, 'sum': summarize(merged)}
        gpu_roles(gpu_use, result['sum'], merged)
        (out / 'result.json').write_text(json.dumps(result, indent=2) + '\n')
        for inst in instances:
            fps = inst['fps']
            print(f'{args.scenario} {inst["output"]}: CPU {inst["total"]["cpu_pct"]:.1f}% '
                  f'PSS {inst["total"]["pss_mib_median"]:.0f} MiB, hardware={inst["hardware"]}, '
                  f'attach/presented {fps["attach_per_s"]:.1f}/{fps["presented_per_s"]:.1f} per s, '
                  f'missing {inst["missing_roles"]}, GPU {inst["gpu"]} {inst["total"]["gpu"]}',
                  flush=True)
            if 'trace_presented_per_s' in fps:
                print(f'    presented per s: engine {number(fps.get("engine_presented_per_s"))}, '
                      f'trace {fps["trace_presented_per_s"]:.1f}, engine window '
                      f'{fps["engine_window"]}', flush=True)
            for output, rates in fps.get('outputs', {}).items():
                print(f'    {output:28} engine presented {rates["presented"]} '
                      f'({rates["presented_per_s"]:.1f} per s)', flush=True)
            for surface, rates in fps['surfaces'].items():
                print(f'    {surface:28} attach/presented {rates["attach_per_s"]:.1f}/'
                      f'{rates["presented_per_s"]:.1f} per s over {rates["connections"]} '
                      f'surface(s) with this id', flush=True)
            for name, r in inst['roles'].items():
                print(f'    {name:28} {r["cpu_pct"]:6.1f}% {r["pss_mib_median"]:7.1f} MiB '
                      f'x{r["processes"]} GPU {r.get("gpu", {})}', flush=True)
            for scope in inst['browser_scope']:
                print(f'    browser {scope["pid"]} in {scope["unit"] or scope["cgroup"]}', flush=True)
        total = result['sum']['total']
        print(f'{args.scenario} sum: CPU {total["cpu_pct"]:.1f}% PSS {total["pss_mib_median"]:.0f} MiB '
              f'(swapped {total["swap_pss_mib_median"]:.0f} MiB)')
        wrong = {inst['output']: [(s['pid'], s['unit'] or s['cgroup']) for s in inst['browser_scope']]
                 for inst in instances
                 if len(inst['browser_scope']) != 1 or inst['browser_scope'][0]['unit'] is None}
        failures = []
        if wrong:
            failures.append('FAIL: an instance needs exactly one browser, in a wlr-web scope; '
                            f'found {wrong}')
        unmeasured = {name: failure for name, (_, failure) in windows.items() if failure}
        if unmeasured:
            failures.append(f'FAIL: engine window {unmeasured}')
        if failures:
            raise SystemExit('\n'.join(failures))
    finally:
        try:
            left = stop_engines(procs, known, STOP_SECONDS)
            if left:
                print(f'killed leftover PIDs {left}', file=sys.stderr)
        finally:
            try:
                if kwin is not None:
                    headless_kwin.stop(kwin)
                    log = temp / 'kwin.log'
                    if log.exists():
                        (out / 'kwin.log').write_bytes(log.read_bytes())
            finally:
                shutil.rmtree(temp, ignore_errors=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
