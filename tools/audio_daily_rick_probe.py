#!/usr/bin/python3
"""Deterministic finite Rick CLI capture orchestration. Dry-run by default.

Parent supplies an already-created own wlr_audio_test_* null sink and frozen binaries.
No assets/PCM copied, analyzer/tolerances changed, sink unload, or production changes.
"""
import argparse
import json
import os
from pathlib import Path
import signal
import struct
import subprocess
import sys
import tempfile
import time

import audio_daily_probe as safe

SCHEDULE = ((5, 'quiet'), (15, 'tone'), (25, 'quiet2'), (35, 'tone2'))
SEGMENTS = '0:0:0:0:10000,35.15625:35.15625:1:1:10000,0:0:0:0:10000,35.15625:35.15625:1:1:10000,0:0:0:0:20000'


def wait_schedule(started, capture, alive, now=time.monotonic, sleep=time.sleep):
    for offset, name in SCHEDULE:
        target = started+offset
        while now() < target:
            alive()
            sleep(min(.05, target-now()))
        alive()
        capture(name, target)


def complete_png(path):
    try:
        with path.open('rb') as stream:
            data = stream.read(16*1024*1024+1)
        return (len(data) <= 16*1024*1024 and data[:8] == b'\x89PNG\r\n\x1a\n'
                and len(data) >= 36 and struct.unpack('>II', data[16:24]) == (1920, 1080)
                and data[-12:] == b'\0\0\0\0IEND\xaeB`\x82')
    except FileNotFoundError:
        return False


def owned_window(env, niri, window_id=None, query=safe.ipc):
    if safe.identity(niri['pid']) != niri:
        raise RuntimeError('owned niri identity changed before window operation')
    matches = [w for w in query(env, 'windows') if w.get('pid') == niri['pid']
               and (window_id is None or w['id'] == window_id)]
    if len(matches) != 1:
        raise RuntimeError('exact owned niri host window not uniquely mapped')
    if safe.identity(niri['pid']) != niri:
        raise RuntimeError('owned niri identity changed during window lookup')
    return matches[0]


def resize_owned(env, nested_env, niri, audit):
    window = owned_window(env, niri)
    window_id = window['id']
    audit['window_before'] = window
    for action, value in [('move-window-to-floating', None), ('set-window-width', '1536'), ('set-window-height', '864')]:
        owned_window(env, niri, window_id)
        command = ['niri', 'msg', 'action', action, '--id', str(window_id)]+([value] if value else [])
        subprocess.run(command, env=env, capture_output=True, check=True, timeout=3)
    readiness_started = time.monotonic()
    deadline = readiness_started+3
    audit['geometry_readiness_started_monotonic'] = readiness_started
    def bounded_query(query_env, kind):
        remaining = deadline-time.monotonic()
        if remaining <= 0:
            raise RuntimeError('geometry readiness deadline exhausted before IPC')
        return json.loads(subprocess.check_output(['niri','msg','--json',kind], env=query_env,
                                                 timeout=remaining, stderr=subprocess.STDOUT))
    audit['geometry_observations'] = []
    while time.monotonic() < deadline:
        observed = {'monotonic': time.monotonic()}
        audit['geometry_observations'].append(observed)
        outputs = bounded_query(nested_env, 'outputs')
        observed['nested_outputs'] = outputs
        # Read host metadata after nested output: both can settle asynchronously.
        window = owned_window(env, niri, window_id, query=bounded_query)
        observed['window'] = window
        workspaces = bounded_query(env, 'workspaces')
        output = next((w['output'] for w in workspaces if w['id'] == window['workspace_id']), None)
        host_output = bounded_query(env, 'outputs').get(output)
        observed['host_output'] = host_output
        audit.update(observed_window=window, observed_nested_outputs=outputs, observed_host_output=host_output)
        active = [o for o in outputs.values() if o.get('current_mode') is not None]
        physical_ready = False
        if len(active) == 1:
            mode = active[0]['modes'][active[0]['current_mode']]
            physical_ready = (mode['width'], mode['height']) == (1920,1080)
        host_ready = (host_output is not None and host_output.get('logical', {}).get('scale') == 1.25
                      and window['layout']['window_size'] == [1536,864])
        observed.update(physical_ready=physical_ready, host_metadata_ready=host_ready)
        observed['completed_monotonic'] = time.monotonic()
        if physical_ready and host_ready:
            if observed['completed_monotonic'] > deadline:
                raise RuntimeError('joint geometry readiness observed after original3s deadline')
            audit['geometry_readiness_completed_monotonic'] = observed['completed_monotonic']
            audit.update(window_after=window, nested_output_after=outputs, host_output=host_output)
            return
        time.sleep(min(.05, max(0, deadline-time.monotonic())))
    raise RuntimeError('physical1920x1080 AND host logical1536x864/scale1.25 readiness not jointly observed within3s')


def run(args):
    os.umask(0o077)
    root = safe.ROOT/'artifacts/audio-daily'
    root.mkdir(parents=True, exist_ok=True)
    report = Path(tempfile.mkdtemp(prefix='rick-deterministic-', dir=root))
    prereg = safe.ROOT/'artifacts/types-scene/audio-daily-rick-cli-preregistered-v2.json'
    result = {'preregistered_v2_sha256':safe.fingerprint(prereg),'status':'FAIL','captures':{},'schedule':list(SCHEDULE),'segments':SEGMENTS,
              'engine_sha256':safe.fingerprint(args.engine),'observer_sha256':safe.fingerprint(args.observer)}
    print(report,flush=True)
    env=dict(os.environ);children=[];tracked={};scopes={};before=set(root.glob('supervisor-*.json'))
    try:
        command=[sys.executable,str(safe.ROOT/'tools/audio_daily_probe.py'),'--engine',str(args.engine),
                 '--project',str(args.project),'--assets',str(args.assets),'--duration','70',
                 '--engine-arg=--audio-source='+args.sink+'.monitor','--run']
        result['driver_command']=command
        with (report/'driver.log').open('wb') as log:
            driver=subprocess.Popen(command,env=env,stdout=log,stderr=subprocess.STDOUT)
        children.append(driver)
        setup_deadline=time.monotonic()+8
        engine=niri=None
        while time.monotonic()<setup_deadline:
            if driver.poll() is not None:raise RuntimeError('finite driver exited during setup')
            for path in set(root.glob('supervisor-*.json'))-before:
                try:
                    journal=json.loads(path.read_text());rows=journal.get('children',[])
                    ns=[r for r in rows if Path(r['exe']).name=='niri']
                    es=[r for r in rows if r['exe']==str(args.engine)]
                    if len(ns)==len(es)==1:
                        supervisor=safe.identity(ns[0]['ppid'])
                        if supervisor['ppid'] != driver.pid or es[0]['ppid'] != supervisor['pid']:continue
                        niri,engine=ns[0],es[0];result['registry']=str(path);break
                except (OSError,ValueError,KeyError):continue
            if engine:break
            time.sleep(.05)
        if engine is None:raise RuntimeError('exact driver-owned engine/niri journal readiness failed')
        if safe.identity(engine['pid'])!=engine or safe.identity(niri['pid'])!=niri:raise RuntimeError('journal identity fence failed')
        entries=(Path('/proc')/str(engine['pid'])/'environ').read_bytes().split(b'\0')
        selected={entry.split(b'=',1)[0].decode():entry.split(b'=',1)[1].decode() for entry in entries if b'=' in entry}
        nested_env=dict(env,WAYLAND_DISPLAY=selected['WAYLAND_DISPLAY'],NIRI_SOCKET=selected['NIRI_SOCKET'])
        if not safe.owned_socket_peer(Path(nested_env['NIRI_SOCKET']),niri):raise RuntimeError('owned nested IPC peer fence failed')
        result.update(engine=engine,niri=niri)
        resize_owned(env,nested_env,niri,result)
        # Enough fixed engine lifetime must remain for all60s stimulus, not just captures.
        engine_age=time.clock_gettime(time.CLOCK_BOOTTIME)-engine['starttime']/os.sysconf('SC_CLK_TCK')
        if engine_age>9:raise RuntimeError('setup consumed fixed70s engine lifetime reserve; stimulus not launched')
        producer_command=[str(args.observer),'--monitor',args.sink+'.monitor','--duration','60',
                          '--stimulus',args.sink,'--segments',SEGMENTS]
        with (report/'monitor.jsonl').open('wb') as out,(report/'monitor.err').open('wb') as err:
            producer_started=time.monotonic()
            producer=subprocess.Popen(producer_command,env=env,stdout=out,stderr=err)
        children.append(producer)
        producer_identity=safe.identity(producer.pid)
        result.update(producer=producer_identity,producer_command=producer_command,
                      producer_spawn_requested_monotonic=producer_started)
        def alive():
            if producer.poll() is not None or driver.poll() is not None:raise RuntimeError('owned finite producer/driver exited before scheduled captures')
            if safe.identity(producer.pid)!=producer_identity or safe.identity(niri['pid'])!=niri:raise RuntimeError('scheduled capture identity fence failed')
        def capture(name,target):
            audit={'scheduled_monotonic':target,'requested_monotonic':time.monotonic(),'path':name+'.png'}
            result['captures'][name]=audit
            if audit['requested_monotonic']-target>.25:raise RuntimeError('deterministic capture scheduling overrun')
            path=report/(name+'.png')
            safe.screenshot_action(nested_env,path,audit)
            until=audit['requested_monotonic']+3
            while time.monotonic()<until and not complete_png(path):time.sleep(.01)
            completed=time.monotonic()
            audit.update(completed_monotonic=completed,png_exists_at_completion=path.exists(),png_complete_iend=complete_png(path))
            if completed>until or not audit['png_complete_iend']:raise RuntimeError('PNG completion/geometry/IEND3s gate failed')
            safe.save(report/'capture-audit.json',{'captures':result['captures']})
        wait_schedule(producer_started,capture,alive)
        producer.wait(timeout=max(.01,producer_started+63-time.monotonic()))
        if producer.returncode:raise RuntimeError('finite observer/stimulus failed')
        driver.wait(timeout=30)
        if driver.returncode:raise RuntimeError('finite70s engine helper failed')
        result['status']='COMPLETED_ANALYZER_REQUIRED'
    except BaseException as error:
        result['error']=f'{type(error).__name__}: {error}'
    finally:
        try:
            safe.remember_descendants(children,tracked)
            safe.remember_scopes(tracked,scopes,env)
        except BaseException as error:
            result['discovery_cleanup_error']=str(error)
        result.update(safe.cleanup_owned(children,tracked,scopes,env))
        if result['cleanup_errors'] or result['owned_descendant_leaks'] or result.get('discovery_cleanup_error'):result['status']='FAIL'
        safe.save(report/'result.json',result)
        safe.save(report/'capture-audit.json',{'captures':result['captures']})
    return 0 if result['status']=='COMPLETED_ANALYZER_REQUIRED' else 1


def main():
    p=argparse.ArgumentParser(description=__doc__)
    for name in ('engine','project','assets','observer'):p.add_argument('--'+name,type=Path,required=True)
    p.add_argument('--sink',required=True);p.add_argument('--run',action='store_true');a=p.parse_args()
    if not a.sink.startswith('wlr_audio_test_') or not all(c.isalnum() or c in '_.-' for c in a.sink):p.error('explicit parent-owned test sink name required')
    if not a.run:print('DRY RUN: engine70s + observed resize + producer60s + fixed5/15/25/35 captures; no native');return 0
    for name in ('engine','project','assets','observer'):setattr(a,name,getattr(a,name).resolve(strict=True))
    return run(a)


if __name__=='__main__':raise SystemExit(main())
