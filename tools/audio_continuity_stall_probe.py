#!/usr/bin/python3
"""One finite exact-owned engine stall case: ready+.250s10ms, ready+1.500s45ms.

BEFORE/AFTER use this same runner, immutable fixture, offsets and observer. Dry-run default.
"""
import argparse
import json
import math
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import time

import audio_daily_probe as safe
from audio_daily_video_session_probe import defaults, inventory, module_identity, protected
from audio_continuity_probe import correct_tone, capture_ms, EXPECTED_RMS, WINDOW_MS


def same_live(record,fd):
    return not select.select([fd],[],[],0)[0] and safe.identity(record['pid'])==record


def resume(record,fd,audit):
    if not same_live(record,fd):raise RuntimeError('exact engine identity/liveness fence before CONT failed')
    audit['CONT_requested_monotonic']=time.monotonic()
    signal.pidfd_send_signal(fd,signal.SIGCONT)
    audit['CONT_completed_monotonic']=time.monotonic()


def inject(record,fd,millis,audit):
    """Always resume the exact owned engine even when observation or timing fails."""
    if record['pid'] in safe.PROTECTED or not same_live(record,fd):raise RuntimeError('STOP identity/protected fence failed')
    audit['STOP_requested_monotonic']=time.monotonic()
    try:
        signal.pidfd_send_signal(fd,signal.SIGSTOP)
        audit['STOP_sent_monotonic']=time.monotonic()
        stop_target=audit['STOP_requested_monotonic']+millis/1000
        until=audit['STOP_requested_monotonic']+.1
        while time.monotonic()<until:
            if not same_live(record,fd):raise RuntimeError('engine identity changed during STOP')
            fields=(Path('/proc')/str(record['pid'])/'stat').read_text().rsplit(') ',1)[1].split()
            if fields[0] in ('T','t'):
                audit['kernel_T_observed_monotonic']=time.monotonic();break
            time.sleep(.001)
        else:raise RuntimeError('owned engine kernel T not observed')
        while time.monotonic()<stop_target:time.sleep(min(.001,stop_target-time.monotonic()))
    finally:
        resume(record,fd,audit)
    audit['request_to_CONT_completed_ms']=(audit['CONT_completed_monotonic']-audit['STOP_requested_monotonic'])*1000
    audit['observed_T_to_CONT_request_ms']=(audit['CONT_requested_monotonic']-audit['kernel_T_observed_monotonic'])*1000
    if millis==10 and audit['request_to_CONT_completed_ms']>=35:raise RuntimeError('negative control actual>=35ms; case invalid')
    if millis==45 and audit['observed_T_to_CONT_request_ms']<35:raise RuntimeError('trigger observed stopped interval<35ms; case invalid')


def ready_window(rows,after=None):
    first=None;previous=None;count=0;confirmed=None
    for row in rows:
        if row.get('event')!='spectrum':continue
        try:stamp=capture_ms(row)
        except (ValueError,TypeError):first=None;previous=None;count=0;confirmed=None;continue
        if after is not None and stamp<after*1000:continue
        key=(row.get('generation'),row.get('sequence'))
        if previous and key==previous[0]:continue
        contiguous=not previous or (key[0]==previous[0][0] and key[1]==previous[0][1]+1 and 0<stamp-previous[1]<=100)
        if row.get('state')=='Fresh' and correct_tone(row) and 0<=float(row.get('capture_age_ms',999))<=100 and contiguous:
            first=stamp if first is None else first;count+=1
            if count>=13 and stamp-first>=500:confirmed={'first_capture_ms':first,'last_capture_ms':stamp,'count':count}
        else:first=None;count=0;confirmed=None
        previous=(key,stamp)
    return confirmed


def load_rows(path):
    if not path.exists():return []
    lines=path.read_text().splitlines();rows=[]
    for i,line in enumerate(lines):
        try:rows.append(json.loads(line))
        except ValueError:
            if i!=len(lines)-1:raise
    return rows


def run(args):
    env=dict(os.environ,WLR_AUDIO_CONTINUITY_TRACE='1',WLR_AUDIO_TRACE='1');safe.REGISTRY=None
    name=f'wlr_audio_test_continuity_stall_{os.getpid()}_{time.monotonic_ns()}'
    result={'status':'FAIL','engine_sha256':args.engine_sha256,'observer_sha256':args.observer_sha256,
            'fixture_sha256':args.fixture_sha256,'sink':name,'injections':[],'native_census':[]}
    result['protected_before']=protected();result['defaults_before']=defaults(env)
    children=[];tracked={};scopes={};engine_pin=None;module=None;engine=None;niri=None
    started=time.monotonic();deadline=started+40;before=set((safe.ROOT/'artifacts/audio-daily').glob('supervisor-*.json'))
    monitor=args.output/'monitor.jsonl'
    def census():
        if engine is None:return 0
        count=sum(str(row.get('properties',{}).get('application.process.id',''))==str(engine['pid']) for row in inventory('sink-inputs',env))
        result['native_census'].append({'monotonic':time.monotonic(),'own_pid_inputs':count})
        if count>1:raise RuntimeError('overlapping native playback inputs for exact engine PID')
        return count
    try:
        module_identity(inventory('sinks',env),inventory('modules',env),name,None)
        value=subprocess.check_output(['pactl','load-module','module-null-sink','sink_name='+name,'rate=48000','channels=2'],env=env,timeout=3,text=True).strip()
        if not value.isdigit():raise ValueError('invalid own module load ID')
        module=int(value);result['saved_load_id']=module
        module_identity(inventory('sinks',env),inventory('modules',env),name,module)
        command=[sys.executable,str(safe.ROOT/'tools/audio_daily_probe.py'),'--engine',str(args.engine),'--project',str(args.project),
                 '--assets',str(args.assets),'--duration','15','--fps','30','--engine-arg=--audio-sink='+name,'--engine-arg=--audio-volume=100','--run']
        result['driver_command']=command
        with (args.output/'driver.log').open('wb') as log:driver=subprocess.Popen(command,env=env,stdout=log,stderr=subprocess.STDOUT)
        children.append(driver)
        until=min(deadline,time.monotonic()+8)
        while time.monotonic()<until:
            if driver.poll() is not None:raise RuntimeError('finite driver exited during journal readiness')
            for path in set((safe.ROOT/'artifacts/audio-daily').glob('supervisor-*.json'))-before:
                try:
                    rows=json.loads(path.read_text()).get('children',[])
                    ns=[r for r in rows if Path(r['exe']).name=='niri'];es=[r for r in rows if r['exe']==str(args.engine)]
                    if len(ns)==len(es)==1:
                        supervisor=safe.identity(ns[0]['ppid'])
                        if supervisor['ppid']==driver.pid and es[0]['ppid']==supervisor['pid']:
                            niri,engine=ns[0],es[0];result['journal']=str(path);break
                except (OSError,ValueError,KeyError):continue
            if engine:break
            time.sleep(.05)
        if engine is None:raise RuntimeError('exact journal-owned engine readiness failed')
        engine_pin=safe.pin_discovered(engine,lambda current:current==engine)
        if engine_pin is None:raise RuntimeError('exact owned engine pin failed')
        entries=(Path('/proc')/str(engine['pid'])/'environ').read_bytes().split(b'\0')
        selected={e.split(b'=',1)[0].decode():e.split(b'=',1)[1].decode() for e in entries if b'=' in e}
        if not safe.owned_socket_peer(Path(selected['NIRI_SOCKET']),niri) or not same_live(engine,engine_pin[0]):raise RuntimeError('owned nested IPC/engine fence failed')
        result.update(engine=engine,niri=niri)
        safe.remember_descendants(children,tracked)
        safe.remember_scopes(tracked,scopes,env)
        command=[str(args.observer),'--monitor',name+'.monitor','--duration','18'];result['observer_command']=command
        with monitor.open('wb') as stdout,(args.output/'observer.err').open('wb') as stderr:
            observer_started=time.monotonic();observer=subprocess.Popen(command,env=env,stdout=stdout,stderr=stderr)
        children.append(observer);result['observer_identity']=safe.identity(observer.pid)
        safe.remember_descendants(children,tracked)
        safe.remember_scopes(tracked,scopes,env)
        ready=None
        while time.monotonic()<observer_started+5:
            safe.remember_descendants(children,tracked)
            safe.remember_scopes(tracked,scopes,env)
            if observer.poll() is not None or driver.poll() is not None:raise RuntimeError('finite processes exited before startup readiness')
            ready=ready_window(load_rows(monitor))
            if ready:break
            time.sleep(.01)
        if not ready or time.monotonic()>observer_started+5:raise RuntimeError('13 correct Fresh >=500ms not ready within5s')
        if census()!=1:raise RuntimeError('startup requires exactly1 engine native input')
        ready_at=time.monotonic();result['ready']={**ready,'confirmed_monotonic':ready_at}
        for offset,millis in ((.250,10),(1.500,45)):
            target=ready_at+offset
            while time.monotonic()<target:time.sleep(min(.01,target-time.monotonic()))
            if millis==45:
                control=result['injections'][0]
                if not ready_window(load_rows(monitor),after=control['CONT_completed_monotonic']):raise RuntimeError('no correct steady500ms after control before fixed trigger')
            if census()!=1:raise RuntimeError('preinjection requires exactly1 engine native input')
            audit={'planned_offset_seconds':offset,'planned_monotonic':target,'requested_ms':millis}
            result['injections'].append(audit)
            if time.monotonic()-target>.1:raise RuntimeError('fixed injection request lateness>100ms; case invalid')
            inject(engine,engine_pin[0],millis,audit)
        trigger=result['injections'][1];recovered=None;first_correct=None
        until=min(deadline,trigger['CONT_completed_monotonic']+5)
        while time.monotonic()<until:
            safe.remember_descendants(children,tracked)
            safe.remember_scopes(tracked,scopes,env)
            rows=load_rows(monitor)
            for row in rows:
                try:
                    if row.get('state')=='Fresh' and capture_ms(row)>=trigger['CONT_completed_monotonic']*1000 and correct_tone(row):
                        first_correct=first_correct or capture_ms(row)/1000
                except (ValueError,TypeError):pass
            recovered=ready_window(rows,after=trigger['CONT_completed_monotonic'])
            if recovered:break
            census();time.sleep(.05)
        result['recovery']={'first_correct_candidate_capture_monotonic':first_correct,
                            'candidate_limit':'may contain old server tail; new generation/uncork/zero barrier requires manual marker review','confirmed_window':recovered,'confirmed_monotonic':time.monotonic()}
        if not recovered or census()!=1 or time.monotonic()>until:raise RuntimeError('trigger did not recover correct500ms +1native within5s')
        while time.monotonic()<deadline and (driver.poll() is None or observer.poll() is None):
            safe.remember_descendants(children,tracked)
            safe.remember_scopes(tracked,scopes,env)
            time.sleep(.1)
        if driver.poll() is None or observer.poll() is None:raise RuntimeError('global40s finite wait exceeded')
        result.update(driver_rc=driver.returncode,observer_rc=observer.returncode)
        if driver.returncode or observer.returncode:raise RuntimeError('finite helper/observer nonzero')
        result['status']='COMPLETED_ORACLE_REQUIRED'
    except BaseException as error:result['error']=f'{type(error).__name__}: {error}'
    finally:
        if engine_pin:
            try:
                if same_live(engine,engine_pin[0]):resume(engine,engine_pin[0],result.setdefault('finally_CONT',{}))
            except BaseException as error:result['finally_CONT_error']=str(error)
        try:safe.remember_descendants(children,tracked);safe.remember_scopes(tracked,scopes,env)
        except BaseException as error:result['discovery_cleanup_error']=str(error)
        result.update(safe.cleanup_owned(children,tracked,scopes,env))
        if engine_pin:os.close(engine_pin[0])
        try:
            owner=module_identity(inventory('sinks',env),inventory('modules',env),name,module)
            if owner is not None:subprocess.run(['pactl','unload-module',str(owner)],env=env,capture_output=True,check=True,timeout=3)
            if module_identity(inventory('sinks',env),inventory('modules',env),name,module) is not None:raise RuntimeError('own module remains')
            result['final_own_pid_inputs']=census() if engine else None
            result['protected_after']=protected();result['defaults_after']=defaults(env)
            if result['protected_after']!=result['protected_before'] or result['defaults_after']!=result['defaults_before'] or result['final_own_pid_inputs']!=0:raise RuntimeError('cleanup/default/protected/input postcondition failed')
        except BaseException as error:result['postcondition_error']=str(error)
        observations=[]
        for row in load_rows(monitor):
            entry={'raw':row}
            if row.get('state')=='Fresh':
                entry['D_ms']=[WINDOW_MS*max(0,1-(v/e)**2) for v,e in zip(row['rms'],EXPECTED_RMS)]
                try:
                    stamp=capture_ms(row)/1000
                    entry['capture_monotonic']=stamp
                    entry['intentional_injection_overlap']=[i for i,a in enumerate(result['injections']) if 'CONT_completed_monotonic' in a and stamp>=a['STOP_requested_monotonic'] and stamp-WINDOW_MS/1000<=a['CONT_completed_monotonic']]
                except (ValueError,TypeError):pass
            observations.append(entry)
        safe.save(args.output/'anomaly.json',{'observations':observations,'note':'intentional-window overlap vs outside; no claim exact audible deficit; engine stop tail retained'})
        result['wall_seconds']=time.monotonic()-started
        if result['cleanup_errors'] or result['owned_descendant_leaks'] or result.get('postcondition_error') or result.get('finally_CONT_error') or result.get('discovery_cleanup_error'):result['status']='FAIL'
        safe.save(args.output/'injection-audit.json',result)
    return 0 if result['status']=='COMPLETED_ORACLE_REQUIRED' else 1


def main():
    p=argparse.ArgumentParser(description=__doc__)
    for name in ('engine','observer','fixture'):p.add_argument('--'+name+('-manifest' if name=='fixture' else ''),type=Path,required=True);p.add_argument('--'+name+'-sha256',required=True)
    for name in ('project','assets','output'):p.add_argument('--'+name,type=Path,required=True)
    p.add_argument('--run',action='store_true');a=p.parse_args()
    for path,expected in ((a.engine,a.engine_sha256),(a.observer,a.observer_sha256),(a.fixture_manifest,a.fixture_sha256)):
        if safe.fingerprint(path)!=expected:p.error('immutable SHA mismatch')
    a.engine=a.engine.resolve(strict=True);a.observer=a.observer.resolve(strict=True)
    a.project=a.project.resolve(strict=True);a.assets=a.assets.resolve(strict=True);manifest=json.loads(a.fixture_manifest.read_text())
    expected=(a.fixture_manifest.resolve().parent/'continuous-scene').resolve()
    if a.project!=expected or a.assets!=expected or manifest.get('schema')!=1:p.error('exact firstparty fixture/project/assets binding failed')
    if len(manifest.get('files',[]))!=8:p.error('expected exact8 fixture files')
    for row in manifest['files']:
        path=(safe.ROOT/row['path']).resolve(strict=True)
        if not path.is_relative_to(expected) or path.stat().st_size!=row['bytes'] or safe.fingerprint(path)!=row['sha256']:p.error('fixture manifest entry mismatch')
    a.output=a.output.resolve()
    if not a.output.is_relative_to(safe.ROOT/'artifacts') or a.output.exists():p.error('unique ignored artifacts output required')
    if not a.run:print('DRY RUN: existing15s nested driver, observer18, fixed10ms+45ms exactengine stalls; no native');return 0
    os.umask(0o077);a.output.mkdir(parents=True);return run(a)


if __name__=='__main__':raise SystemExit(main())
