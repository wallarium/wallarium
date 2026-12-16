#!/usr/bin/python3
"""Price of Web wallpapers by CEF process role, on a headless KWin.

Answers what a second independent CEF instance costs and which part of it a
shared instance could save. Each scenario starts a private headless KWin
(`tools/headless_kwin.py`) and one `wallarium background PROJECT --monitor OUT
--fps 30 --mute --presentation-mode source --web-helper BUILD/wlr-cef-helper
--web-runtime RT` per output; no manager. Scenarios:

  one        one output 2560x1440, scale 1;
  same       two outputs 2560x1440, scale 1;
  different  Virtual-0 2880x1800 at scale 1.25 (2304x1440 logical) and
             Virtual-1 2560x1440 at scale 1 (mode and scale set through
             kscreen-doctor on the same KWin).

After --warmup s the tool samples once a second for --measure s. Per engine
instance and per role:
  - CPU % of one core: utime+stime deltas of processes alive at both ends of
    the window (processes that came or went inside it are counted separately);
  - PSS and SwapPss: /proc/PID/smaps_rollup summed per role in every sample,
    median over the samples (SwapPss is the part held in swap, not in PSS).
Roles: worker (the wallarium process), wrapper (bwrap, systemd-run, the
helper's --caps-bootstrap launcher), browser (wlr-cef-helper without --type=),
gpu-process, renderer, zygote, zygote-child, utility:<--utility-sub-type>, and
other:<executable> for anything else. Zygote forks keep the zygote's command
line; their type comes from tools/cef_ab.py `process_type`.
The CEF GPU process is checked for a hardware path as in tools/cef_ab.py, and
frames per output are counted in the engine's WAYLAND_DEBUG=client trace.

Isolation: private XDG tree and XDG_RUNTIME_DIR with KWin's socket in it,
absolute WAYLAND_DISPLAY, no PULSE_SERVER, --mute. Only the user manager's
`systemd` and `bus` entries are linked in, for the browser's resource scope.
Processes are stopped by their own PIDs (SIGTERM, SIGKILL after a deadline).

Writes OUT/result.json, OUT/commands.txt and one trace log per output.

usage:
  python3 -I tools/cef_roles.py --build DIR --cef-runtime DIR --project DIR
         --scenario one|same|different --out DIR [--warmup 10] [--measure 30]
"""
import argparse
import json
import os
from pathlib import Path
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from cef_ab import (  # noqa: E402
    CLK, argv_of, engine_argv, flag, gpu_process_check, parent_of, process_type, read_process,
    start_engine, stop_engines, trace_rates, tree)
import headless_kwin  # noqa: E402

BASE = (2560, 1440)
SCENARIOS = {
    'one': {'outputs': 1, 'layout': {}},
    'same': {'outputs': 2, 'layout': {}},
    'different': {'outputs': 2, 'layout': {'Virtual-0': {'mode': (2880, 1800), 'scale': 1.25},
                                           'Virtual-1': {'position': (2304, 0)}}},
}
WRAPPERS = {'bwrap', 'systemd-run'}
STOP_SECONDS = 15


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


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--build', type=Path, required=True)
    parser.add_argument('--cef-runtime', type=Path, required=True)
    parser.add_argument('--project', type=Path, required=True)
    parser.add_argument('--scenario', choices=SCENARIOS, required=True)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--warmup', type=int, default=10)
    parser.add_argument('--measure', type=int, default=30)
    args = parser.parse_args()
    build = args.build.resolve()
    for name in ('wallarium', 'wlr-cef-helper'):
        if not (build / name).is_file():
            raise SystemExit(f'missing {build / name}')
    scenario = SCENARIOS[args.scenario]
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
        outputs = sorted(shown)
        env = {k: v for k, v in os.environ.items()
               if k not in headless_kwin.LIVE_ENDPOINTS and k != 'PULSE_SERVER'} | xdg | {
            'WAYLAND_DISPLAY': str(runtime / socket), 'WAYLAND_DEBUG': 'client'}
        env.setdefault('DBUS_SESSION_BUS_ADDRESS', f'unix:path={live}/bus')
        traces = {}
        for output in outputs:
            argv = engine_argv(build, args.project.resolve(), output,
                               args.warmup + args.measure + 20, args.cef_runtime.resolve())
            commands.append(argv)
            traces[output] = out / f'{output}.log'
            procs.append(start_engine(argv, env, traces[output]))
        (out / 'commands.txt').write_text(''.join(shlex.join(c) + '\n' for c in commands))
        time.sleep(args.warmup)
        dead = {o: p.returncode for o, p in zip(outputs, procs) if p.poll() is not None}
        if dead:
            raise SystemExit(f'FAIL: engine exited during warm-up {dead}; see {out}')
        offsets0 = {o: t.stat().st_size for o, t in traces.items()}
        series = {o: [] for o in outputs}
        gpu = {o: gpu_process_check([p.pid]) for o, p in zip(outputs, procs)}
        processes = {o: inventory(p.pid) for o, p in zip(outputs, procs)}
        t0 = time.monotonic()
        for tick in range(args.measure + 1):
            time.sleep(max(0.0, t0 + tick - time.monotonic()))
            for output, p in zip(outputs, procs):
                s = sample(p.pid)
                series[output].append(s)
                known.update(s['procs'])
        offsets1 = {o: t.stat().st_size for o, t in traces.items()}
        dead = {o: p.returncode for o, p in zip(outputs, procs) if p.poll() is not None}
        if dead:
            raise SystemExit(f'FAIL: engine exited during the window {dead}; see {out}')
        instances = []
        for output, p in zip(outputs, procs):
            summary = summarize(series[output])
            roles = summary['roles']
            missing = [r for r in ('worker', 'browser', 'gpu-process', 'renderer') if r not in roles]
            instances.append({
                'output': output, 'layout': shown[output], 'engine_pid': p.pid, **summary,
                'missing_roles': missing,
                'fps': trace_rates(traces[output], offsets0[output], offsets1[output], summary['seconds']),
                'gpu_process': gpu[output],
                'processes': processes[output],
                'hardware': bool(gpu[output]) and all(g['hardware'] for g in gpu[output])})
        merged = [merge([series[o][i] for o in outputs]) for i in range(len(series[outputs[0]]))]
        result = {
            'scenario': args.scenario, 'project': str(args.project.resolve()),
            'build': str(build), 'cef_runtime': str(args.cef_runtime.resolve()),
            'warmup_s': args.warmup, 'measure_s': args.measure,
            'sha256': subprocess.check_output(['sha256sum', str(build / 'wallarium'),
                                               str(build / 'wlr-cef-helper')], text=True).splitlines(),
            'kwin_version': subprocess.run(['kwin_wayland', '--version'], capture_output=True,
                                           text=True).stdout.strip(),
            'cpus': os.cpu_count(), 'loadavg_start': Path('/proc/loadavg').read_text().strip(),
            'layout': shown, 'commands': [shlex.join(c) for c in commands],
            'instances': instances, 'sum': summarize(merged)}
        (out / 'result.json').write_text(json.dumps(result, indent=2) + '\n')
        for inst in instances:
            fps = inst['fps']
            print(f'{args.scenario} {inst["output"]}: CPU {inst["total"]["cpu_pct"]:.1f}% '
                  f'PSS {inst["total"]["pss_mib_median"]:.0f} MiB, hardware={inst["hardware"]}, '
                  f'attach/presented {fps["attach_per_s"]:.1f}/{fps["presented_per_s"]:.1f} per s, '
                  f'missing {inst["missing_roles"]}', flush=True)
            for name, r in inst['roles'].items():
                print(f'    {name:28} {r["cpu_pct"]:6.1f}% {r["pss_mib_median"]:7.1f} MiB '
                      f'x{r["processes"]}', flush=True)
        total = result['sum']['total']
        print(f'{args.scenario} sum: CPU {total["cpu_pct"]:.1f}% PSS {total["pss_mib_median"]:.0f} MiB '
              f'(swapped {total["swap_pss_mib_median"]:.0f} MiB)')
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
