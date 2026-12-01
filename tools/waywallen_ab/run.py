#!/usr/bin/python3
"""Re-run the Wallarium side of the 2026-11-23 physical-desktop A/B comparison.

"Было" are the H (a35f129f) rows of `artifacts/waywallen-compare/perf/physical.md`;
this runs the same player commands from --bin-dir and measures
them with the unchanged samplers of that series, copied here verbatim:
live.py, measure.py, live-cadence.py, presentation-summary.py. The original
drivers (origin-*.py, origin-run-h-web.sh) are not called by anything; they
record how the "Было" rows were taken, with Waywallen too, and depend on /tmp
directories of that series. Here only the Rust side runs, tags A1 and A2.

Scenarios (as in the report, both physical outputs eDP-1 and HDMI-A-1):
  abstract  1888636115 `mirror-background --screen eDP-1@30 --screen HDMI-A-1@30
            --presentation-mode fixed --mute` + shader/script workers; warm-up 3 s,
            measure 10 s (physical-abstract).
  video     1214148605 Animated Forest Snow 4K `mirror-background --screen
            eDP-1@60 --screen HDMI-A-1@60 --presentation-mode source
            --audio-volume 30`; warm-up 3 s, measure 10 s (physical-video-cadence2).
  clock     2239404078 black_clock, one `background --fps 30 --mute
            --presentation-mode source` per output with the CEF helper/runtime;
            warm-up 10 s, measure 20 s, two browser scopes (physical-web).

Per run: the player starts in a transient `systemd-run --user --scope` unit with
WAYLAND_DEBUG=client (the trace gives commits/feedback/presented per second);
both background layers must map; live.py samples the scope cgroup (CPU of the
whole tree), PSS/RSS, DRM fdinfo (GPU Render/Video) and the niri process once a
second; the scope is stopped by its unit name (our own unit only).

Differences from 2026-11-23 that the window must accept (or fix by flag):
  - audio of the video scenario goes to a temporary null sink (module-null-sink,
    unloaded by its module index) at volume 30, not to the speakers: --audio real
    restores the original exactly;
  - the original stopped wallarium.service itself and switched both
    outputs to empty workspaces. Here the service is NOT touched: preflight
    refuses while it is active (the installation owner stops it before the run) unless
    --service-running-ok; --switch-workspaces focuses existing empty workspaces
    and restores the previous ones afterwards, otherwise both active workspaces
    must already be empty. --smoke skips both checks and the PNG proofs.

usage:
  python3 -I tools/waywallen_ab/run.py --bin-dir DIR --out DIR [--scenario abstract,video,clock]
      [--tags A1,A2] [--switch-workspaces] [--audio null|real] [--cef-runtime DIR] [--smoke]
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import shutil
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from measure import stop  # noqa: E402  (verbatim sampler helpers of the 2026-11-23 series)

STEAM = Path.home() / '.local/share/Steam/steamapps'
ASSETS = STEAM / 'common/wallpaper_engine/assets'
WORKSHOP = STEAM / 'workshop/content/431960'
OUTPUTS = ('HDMI-A-1', 'eDP-1')
SERVICE = 'wallarium.service'
NULL_SINK = 'wlr-gate-i-null'
SCENARIOS = {
    'abstract': {'id': '1888636115', 'warmup': 3, 'measure': 10},
    'video': {'id': '1214148605', 'warmup': 3, 'measure': 10},
    'clock': {'id': '2239404078', 'warmup': 10, 'measure': 20},
}


def niri(kind):
    return json.loads(subprocess.check_output(['niri', 'msg', '-j', kind], timeout=3))


def niri_pid():
    path = Path(os.environ['NIRI_SOCKET'])
    return int(path.stem.rsplit('.', 1)[-1])


def player(name, bin_dir, out, tag, args):
    project = WORKSHOP / SCENARIOS[name]['id']
    if name == 'abstract':
        return [str(bin_dir / 'wallarium'), 'mirror-background', str(project), '--assets', str(ASSETS),
                '--screen', 'eDP-1@30', '--screen', 'HDMI-A-1@30', '--duration', '20',
                '--presentation-mode', 'fixed', '--mute',
                '--shader-worker', str(bin_dir / 'wlr-shader-worker'),
                '--script-worker', str(bin_dir / 'wlr-script-worker')], [out / f'{tag}-wayland.log']
    if name == 'video':
        argv = [str(bin_dir / 'wallarium'), 'mirror-background', str(project), '--assets', str(ASSETS),
                '--screen', 'eDP-1@60', '--screen', 'HDMI-A-1@60', '--duration', '20',
                '--presentation-mode', 'source', '--audio-volume', '30']
        if args.audio == 'null':
            argv += ['--audio-sink', NULL_SINK]
        return argv, [out / f'{tag}-wayland.log']
    # clock: run-h-web of 2026-11-23 with the bin dir and runtime as arguments.
    script = HERE / 'run-web.sh'
    return ([str(script), str(out / tag), str(bin_dir), str(args.cef_runtime), str(project)],
            [out / f'{tag}-{o}-wayland.log' for o in OUTPUTS])


def check_layers(process, traces, timeout=12):
    end = time.monotonic() + timeout
    while time.monotonic() < end and process.poll() is None:
        active = {l['output'] for l in niri('layers')
                  if l['layer'] == 'Background' and 'wallarium' in l['namespace'].lower()}
        # Our own layers are told apart from the live service by being new: the
        # service is stopped in the window; in a smoke both may be present.
        if set(OUTPUTS) <= active:
            contents = ''.join(t.read_text(errors='replace') for t in traces if t.exists())
            if all(o in contents for o in OUTPUTS) and 'wl_surface' in contents:
                return niri('layers')
        time.sleep(0.25)
    raise RuntimeError(f'player did not map both background layers; see {traces}')


def visibility():
    workspaces = niri('workspaces')
    active = {w['output']: w['id'] for w in workspaces if w['is_active'] and w['output'] in OUTPUTS}
    visible = [w['id'] for w in niri('windows') if w['workspace_id'] in active.values()]
    return {'active_workspace_ids': active, 'visible_window_ids': visible,
            'overview': niri('overview-state')['is_open']}


def proof(out, label):
    state = visibility()
    if not state['visible_window_ids'] and not state['overview']:
        for output in OUTPUTS:
            png = subprocess.check_output(['grim', '-s', '.25', '-o', output, '-'], timeout=5)
            (out / f'{label}-{output}.png').write_bytes(png)
    (out / f'{label}-visibility.json').write_text(json.dumps(state, indent=2) + '\n')


def run_tag(name, tag, args, out, npid):
    spec = SCENARIOS[name]
    unit_base = f'wallpaper-gate-i-{os.getpid()}-{name}-{tag.lower()}'
    unit = unit_base + '.scope'
    argv, traces = player(name, args.bin_dir, out, tag, args)
    # Isolation: own XDG_RUNTIME_DIR (systemd-run reaches the user bus through
    # DBUS_SESSION_BUS_ADDRESS), absolute Wayland socket, sound only to the null sink.
    env = dict(os.environ, WAYLAND_DEBUG='client', XDG_RUNTIME_DIR=args.runtime,
               WAYLAND_DISPLAY=args.wayland,
               PULSE_SERVER=args.pulse if name == 'video' else 'unix:/nonexistent')
    launch = ['systemd-run', '--user', '--scope', '--quiet', '--unit', unit_base, *argv]
    with traces[0].open('wb') as sink:
        process = subprocess.Popen(launch, env=env, stdin=subprocess.DEVNULL, stdout=sink, stderr=sink)
    try:
        (out / f'{tag}-layers-ready.json').write_text(json.dumps(check_layers(process, traces), indent=2))
        if not args.smoke:
            proof(out, f'{tag}-before')
        sample = [sys.executable, str(HERE / 'live.py'), '--out', str(out / f'{tag}.json'), '--unit', unit,
                  '--niri', str(npid), '--warmup', str(args.warmup or spec['warmup']),
                  '--measure', str(args.measure or spec['measure']), '--visibility', '--skip-desktop']
        for trace in traces:
            sample += ['--trace', str(trace)]
        if name == 'clock':
            sample += ['--expect-browser-scopes', '2']
        with (out / f'{tag}-live.stdout').open('w') as log:
            subprocess.run(sample, check=True, stdout=log, timeout=90)
        if not args.smoke:
            proof(out, f'{tag}-after')
    finally:
        subprocess.run(['systemctl', '--user', 'stop', unit], timeout=10, check=False)
        stop(process)
    cadence = subprocess.run([sys.executable, str(HERE / 'live-cadence.py'), str(out / f'{tag}.json')],
                             capture_output=True, text=True)
    presented = subprocess.run([sys.executable, str(HERE / 'presentation-summary.py'), str(out / f'{tag}.json')],
                               capture_output=True, text=True)
    (out / f'{tag}-cadence.json').write_text(cadence.stdout or cadence.stderr)
    (out / f'{tag}-presentation.txt').write_text(presented.stdout or presented.stderr)
    return summarize(name, tag, out)


def summarize(name, tag, out):
    run = json.loads((out / f'{tag}.json').read_text())
    s = run['summary']
    p = s['player']
    cpu = p.get('known_cpu_pct_one_core_with_browser_scopes', p.get('cgroup_cpu_pct_one_core', p['cpu_pct_one_core']))
    gpu = p['gpu_engine_busy_pct']
    row = {'scenario': name, 'tag': tag, 'cpu_pct': cpu, 'rss_mib': p.get('median_rss_mib'),
           'pss_mib': p.get('median_pss_mib'), 'gpu_render_pct': gpu.get('drm-engine-render'),
           'gpu_video_pct': gpu.get('drm-engine-video'), 'niri_cpu_pct': s['niri']['cpu_pct_one_core'],
           'elapsed_s': run['elapsed_s'], 'visibility': run['visibility_by_second'][:1]}
    text = (out / f'{tag}-presentation.txt').read_text()
    try:
        data = json.loads(text.split(' ', 1)[1])
        row['presented_per_second'] = {k: v.get('presented_per_second') for k, v in data.items()}
        row['buffers_per_second'] = {k: sum(v['buffers'].values()) / run['elapsed_s'] for k, v in data.items()}
        row['commits_per_second'] = {k: sum(v['commits'].values()) / run['elapsed_s'] for k, v in data.items()}
    except (IndexError, ValueError, KeyError):
        row['presentation_error'] = text[-300:]
    return row


def preflight(args):
    active = subprocess.run(['systemctl', '--user', 'is-active', SERVICE], capture_output=True, text=True).stdout.strip()
    if active == 'active' and not (args.service_running_ok or args.smoke):
        sys.exit(f'{SERVICE} is active: stop it for the measurement window (or pass --service-running-ok)')
    for name in ('wallarium', 'wlr-shader-worker', 'wlr-script-worker'):
        if not (args.bin_dir / name).is_file():
            sys.exit(f'missing {args.bin_dir / name}')
    if 'clock' in args.scenario:
        if not (args.bin_dir / 'wlr-cef-helper').is_file() or not args.cef_runtime.is_dir():
            sys.exit(f'clock needs {args.bin_dir}/wlr-cef-helper and --cef-runtime ({args.cef_runtime})')


def empty_workspaces():
    workspaces = niri('workspaces')
    occupied = {w['workspace_id'] for w in niri('windows')}
    saved = {'active': {w['output']: w['id'] for w in workspaces if w['is_active']},
             'focused': next(w['output'] for w in workspaces if w['is_focused'])}
    empty = {}
    for output in OUTPUTS:
        targets = [w for w in workspaces if w['output'] == output and w['id'] not in occupied]
        if not targets:
            sys.exit(f'no empty workspace on {output}')
        empty[output] = targets[0]
    return saved, empty


def focus(output, ident):
    ws = next(w for w in niri('workspaces') if w['id'] == ident)
    subprocess.run(['niri', 'msg', 'action', 'focus-monitor', output], check=True, timeout=5)
    subprocess.run(['niri', 'msg', 'action', 'focus-workspace', str(ws['idx'])], check=True, timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--bin-dir', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--scenario', default='abstract,video,clock')
    parser.add_argument('--tags', default='A1,A2')
    parser.add_argument('--audio', choices=('null', 'real'), default='null')
    parser.add_argument('--cef-runtime', type=Path,
                        default=Path.home() / '.local/share/wallarium/runtime/cef135-135.0.17')
    parser.add_argument('--switch-workspaces', action='store_true')
    parser.add_argument('--service-running-ok', action='store_true')
    parser.add_argument('--smoke', action='store_true', help='one tag, measure 5 s, no checks, no PNG')
    parser.add_argument('--warmup', type=int)
    parser.add_argument('--measure', type=int)
    args = parser.parse_args()
    args.bin_dir = args.bin_dir.resolve()
    args.scenario = args.scenario.split(',')
    tags = args.tags.split(',')
    if args.smoke:
        tags, args.measure = tags[:1], args.measure or 5
        args.warmup = 0 if args.warmup is None else args.warmup
    preflight(args)
    real_runtime = os.environ['XDG_RUNTIME_DIR']
    wayland = os.environ['WAYLAND_DISPLAY']
    args.wayland = wayland if wayland.startswith('/') else os.path.join(real_runtime, wayland)
    args.pulse = f'unix:{real_runtime}/pulse/native'
    os.environ.setdefault('DBUS_SESSION_BUS_ADDRESS', f'unix:path={real_runtime}/bus')
    args.runtime = tempfile.mkdtemp(prefix='wlr-gate-i-ab.')
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    npid = niri_pid()
    module = None
    saved = None
    rows = []
    try:
        if 'video' in args.scenario and args.audio == 'null':
            module = subprocess.check_output(['pactl', 'load-module', 'module-null-sink',
                                              f'sink_name={NULL_SINK}'], text=True, timeout=5).strip()
        if args.switch_workspaces:
            saved, empty = empty_workspaces()
            for output, ws in empty.items():
                focus(output, ws['id'])
            subprocess.run(['niri', 'msg', 'action', 'focus-monitor', saved['focused']], check=True, timeout=5)
        elif not args.smoke:
            state = visibility()
            if state['visible_window_ids'] or state['overview']:
                sys.exit('both active workspaces must be empty (or --switch-workspaces)')
        for name in args.scenario:
            for tag in tags:
                row = run_tag(name, tag, args, out, npid)
                rows.append(row)
                print(json.dumps(row), flush=True)
                with (out / 'rows.jsonl').open('a') as stream:
                    stream.write(json.dumps(row) + '\n')
    finally:
        shutil.rmtree(args.runtime, ignore_errors=True)
        if module:
            subprocess.run(['pactl', 'unload-module', module], timeout=5, check=False)
        if saved:
            for output, ident in saved['active'].items():
                if output in OUTPUTS:
                    focus(output, ident)
            subprocess.run(['niri', 'msg', 'action', 'focus-monitor', saved['focused']], timeout=5, check=False)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
