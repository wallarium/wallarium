#!/usr/bin/python3
"""Thin finite same-tone continuity baseline/after wrapper and read-only FFT oracle.

D is zero-equivalent energy deficit, not an exact audible gap or a sub5ms click detector.
"""
import argparse
import json
import math
import os
from pathlib import Path
import re
import subprocess
import time

import audio_daily_probe as safe
from audio_daily_video_session_probe import defaults, inventory, module_identity, protected

EXPECTED_RMS = (.3535533905932738, .1767766952966369)
WINDOW_MS = 2048/48000*1000


def capture_ms(row):
    value=row.get('captured_at_monotonic')
    match=re.fullmatch(r'Instant \{ tv_sec: ([0-9]+), tv_nsec: ([0-9]+) \}',value or '')
    if not match:raise ValueError('missing exact capture Instant')
    return int(match[1])*1000+int(match[2])/1e6


def correct_bands(row):
    rms=row.get('rms',[]);left=row.get('left',[]);right=row.get('right',[])
    if len(rms)!=2 or len(left)!=64 or len(right)!=64:return False
    return (all(math.isfinite(v) for v in rms+left+right)
            and abs(left[33]-.5)<.035 and abs(right[46]-.25)<.035
            and left[46]<.015 and right[33]<.015
            and max(range(64),key=left.__getitem__)==33 and max(range(64),key=right.__getitem__)==46)


def correct_tone(row):
    return correct_bands(row) and all(abs(row['rms'][c]/EXPECTED_RMS[c]-1)<=.02 for c in range(2))


def boundary_ms(row):
    if 'wall_unix_ns' in row:return float(row['wall_unix_ns'])/1e6
    if 'now_unix_ns' in row:return float(row['now_unix_ns'])/1e6
    return float(row['wall_unix_ms'])


def analyze(rows, producer_rows=None, authored_quiet=()):
    """Retain every observation; UNKNOWN evidence never vanishes from scoring.

    Readiness: first <=5s, then500ms contiguous correct Fresh. Score every later
    tone window through explicit stop_request wall boundary. Adjacent seq+1/samegen
    pair max per-channel sumD >5ms => FLAG. Holes/states/time/age/gaps => UNKNOWN.
    Literal fixture bands33/46 and existing .025/.035/.015 calibration only.
    """
    out={'formula':'2048/48000*1000*max(0,1-(rms/E)^2)', 'expected_rms':EXPECTED_RMS,
         'expected_bands':[33,46],'observations':[],'flags':[],'unknown':[],
         'capture_age_limit_ms':100,'capture_gap_unknown_ms':100,
         'scope':'zero-equivalent FFT energy deficit; not exact audible duration or sub5ms clicks'}
    boundaries=rows if producer_rows is None else producer_rows
    starts=[r for r in boundaries if r.get('event')=='start'];ends=[r for r in boundaries if r.get('event')=='stop_request']
    if len(starts)!=1:out['unknown'].append('missing/ambiguous start boundary')
    if len(ends)!=1:out['unknown'].append('missing/ambiguous explicit stop_request boundary')
    start=boundary_ms(starts[0]) if len(starts)==1 else None
    end=boundary_ms(ends[0]) if len(ends)==1 else None
    ready_first=None;ready_count=0;ready_at=None;previous=None;pair_previous=None;max_pair=[0.,0.]
    for index,row in enumerate(rows):
        if row.get('event')!='spectrum':continue
        observation={'index':index,'raw':row,'classification':'unscored_startup'}
        out['observations'].append(observation)
        try:
            wall=float(row['now_unix_ns'])/1e6
            relative=wall-start if start is not None else None
            observation.update(observed_wall_ms=wall,relative_ms=relative)
            if relative is not None and relative<0:
                observation['classification']='before_producer_start';continue
            stamp=capture_ms(row);age=float(row['capture_age_ms'])
            captured_wall=float(row['captured_unix_ns_estimate'])/1e6
            observation.update(capture_ms=stamp,captured_wall_ms=captured_wall,
                               source_window_wall_ms=[captured_wall-WINDOW_MS,captured_wall])
            sequence=row['sequence'];generation=row['generation'];rms=row['rms']
            if not math.isfinite(captured_wall) or len(rms)!=2 or any(not math.isfinite(v) or v<0 for v in rms):raise ValueError('invalid capture/RMS')
            if start is not None and captured_wall<start:
                observation['classification']='before_producer_start';continue
        except (ValueError,TypeError,KeyError) as error:
            if ready_at is None:observation['startup_problems']=[str(error)]
            else:out['unknown'].append({'index':index,'reason':str(error)})
            previous=None;pair_previous=None;ready_first=None;ready_count=0;continue
        if previous and generation==previous[0]['generation'] and sequence==previous[0]['sequence']:
            observation['classification']='duplicate_not_counted';continue
        quiet=relative is not None and any(a<=relative<=b for a,b in authored_quiet)
        if quiet:
            observation['classification']='declared_authored_quiet';pair_previous=None;previous=(row,stamp);continue
        problems=[]
        if row.get('state')!='Fresh':problems.append('Stale/Unavailable/nonFresh')
        if not math.isfinite(age) or not 0<=age<=100:problems.append('capture age missing/outside100ms')
        if previous:
            old,old_stamp=previous
            if generation!=old['generation']:problems.append('generation changed')
            if sequence!=old['sequence']+1:problems.append('sequence hole/nonmonotonic')
            if stamp<=old_stamp:problems.append('capture nonmonotonic')
            if stamp-old_stamp>100:problems.append('capture gap exceeds100ms')
        previous=(row,stamp)
        if ready_at is None:
            if not problems and correct_tone(row):
                ready_first=stamp if ready_first is None else ready_first
                ready_count+=1
                if ready_count>=13 and stamp-ready_first>=500:
                    if relative is None or relative>5000:out['unknown'].append('startup correct500ms not established within5s')
                    else:ready_at=wall;out['scored_start_wall_ms']=ready_at
            else:ready_first=None;ready_count=0
            # Startup states are retained, not silently used as scored clean windows.
            observation['startup_problems']=problems
            continue
        observation['problems']=problems
        if end is None or captured_wall<=end:
            observation['classification']='scored_tone'
            if problems:out['unknown'].append({'index':index,'reasons':problems})
            deficit=[WINDOW_MS*max(0,1-(rms[c]/EXPECTED_RMS[c])**2) for c in range(2)]
            observation['D_ms']=deficit
            if row.get('state')=='Fresh' and (rms==[0.,0.] or not correct_bands(row)):
                out['flags'].append({'index':index,'reason':'fullzero/wrongband'})
            if pair_previous and row.get('state')=='Fresh':
                old,old_d=pair_previous
                if old['generation']==generation and sequence==old['sequence']+1:
                    sums=[old_d[c]+deficit[c] for c in range(2)]
                    max_pair=[max(max_pair[c],sums[c]) for c in range(2)]
                    if max(sums)>5:out['flags'].append({'index':index,'reason':'adjacent zero-equivalent deficit>5ms','sum_D_ms':sums})
            pair_previous=(row,deficit) if row.get('state')=='Fresh' else None
        else:
            observation['classification']='straddles_stop_request' if captured_wall-WINDOW_MS<end else 'after_stop_request'
            pair_previous=None
    if ready_at is None:out['unknown'].append('no valid startup readiness')
    if end is not None:
        out['stop_request_wall_ms']=end
        scored=[o for o in out['observations'] if o['classification']=='scored_tone']
        out['observed_scored_seconds']=(end-ready_at)/1000 if ready_at is not None else None
        out['last_sample_to_stop_ms']=end-scored[-1]['captured_wall_ms'] if scored else None
        if not scored or end-scored[-1]['captured_wall_ms']>100:
            out['unknown'].append('unobserved scored tail before explicit stop request')
    out['max_adjacent_sum_D_ms']=max_pair
    out['status']='FLAG' if out['flags'] else ('UNKNOWN' if out['unknown'] else 'NO_FLAG_IN_OBSERVED_SAME_TONE_SPAN')
    return out


def producer_stop_classification(rows, trace, duration):
    """A nonzero result after requested retirement is not an unforced audio stop."""
    stops=[(i,row) for i,row in enumerate(rows) if row.get('event')=='stop_request']
    evidence=[]
    if len(stops)!=1:return {'classification':'unforced_or_unknown_stop','reason':'no unique requested stop boundary'}
    index,stop=stops[0]
    elapsed=stop.get('elapsed_ns')
    if type(elapsed) is not int or elapsed<duration*1_000_000_000:
        return {'classification':'unforced_or_unknown_stop','reason':'stop request before scheduled duration or missing elapsed_ns'}
    for row in rows[:index]:
        if row.get('event') in ('error','operational_fault','fault'):
            evidence.append({'source':'producer_json','event':row})
    stop_wall=boundary_ms(stop)
    anchor=re.search(r'audio-continuity-native[^\n]*epoch=(Instant \{ tv_sec: [0-9]+, tv_nsec: [0-9]+ \}) wall_unix_ms=([0-9.]+)',trace)
    for match in re.finditer(r'audio-trace event=underflow at=(Instant \{ tv_sec: [0-9]+, tv_nsec: [0-9]+ \})',trace):
        if anchor is None:
            evidence.append({'source':'underflow_trace','chronology':'unknown'});continue
        at_wall=float(anchor[2])+capture_ms({'captured_at_monotonic':match[1]})-capture_ms({'captured_at_monotonic':anchor[1]})
        if at_wall<stop_wall:evidence.append({'source':'underflow_trace','wall_ms':at_wall,'before_stop_request':True})
    return {'classification':'unforced_or_unknown_stop' if evidence else 'nonzero_after_scheduled_stop_request',
            'stop_elapsed_ms':elapsed/1e6,'stop_request_wall_ms':stop_wall,'earlier_operational_evidence':evidence,
            'note':'overall producer nonzero remains FAIL; scheduled post-request quiet is not a dropout'}


def run(args):
    env=dict(os.environ,WLR_AUDIO_CONTINUITY_TRACE='1',WLR_AUDIO_TRACE='1');safe.REGISTRY=None
    name=f'wlr_audio_test_continuity_{os.getpid()}_{time.monotonic_ns()}'
    module=None;children=[];tracked={};scopes={};processes={};root_pins=[]
    before=protected();device_before=defaults(env)
    result={'status':'FAIL','binary_sha256':args.sha256,'sink':name,'protected_before':before,
            'defaults_before':device_before,'duration':args.duration,'samples':[]}
    started=time.monotonic();log=args.output/'monitor.jsonl';producer_log=args.output/'producer.jsonl'
    try:
        if module_identity(inventory('sinks',env),inventory('modules',env),name,None) is not None:raise RuntimeError('own unique sink already exists')
        loaded=subprocess.check_output(['pactl','load-module','module-null-sink','sink_name='+name,'rate=48000','channels=2'],env=env,timeout=3,text=True).strip()
        if not loaded.isdigit():raise ValueError('invalid own module load ID')
        module=int(loaded);result['saved_load_id']=module
        module_identity(inventory('sinks',env),inventory('modules',env),name,module)
        for role,duration in [('observer',args.duration+10),('producer',args.duration)]:
            command=['/usr/bin/timeout','--signal=TERM','--kill-after=3s','135s',str(args.binary),
                     '--monitor',name+'.monitor','--duration',str(duration)]
            if role=='producer':command+=['--stimulus',name,'--segments',f'750:3000:0.5:0.25:{args.duration*1000}']
            result[role+'_command']=command
            stdout_path=log if role=='observer' else producer_log
            stderr_path=args.output/('observer-trace.log' if role=='observer' else 'trace.log')
            with stdout_path.open('wb') as stdout,stderr_path.open('wb') as stderr:
                result[role+'_spawn_requested_monotonic']=time.monotonic()
                child=subprocess.Popen(command,env=env,start_new_session=True,stdout=stdout,stderr=stderr)
            children.append(child);root=safe.identity(child.pid)
            pin=safe.pin_discovered(root,lambda current:current['ppid']==os.getpid())
            if pin is None:raise RuntimeError('own timeout root identity fence failed')
            root_pins.append(pin);result[role+'_root']=root
        positive=False;next_sample=started
        while any(child.poll() is None for child in children):
            safe.remember_descendants(children,tracked);safe.remember_scopes(tracked,scopes,env)
            for _,record in tracked.values():
                if record['exe']==str(args.binary):
                    try:
                        argv=(Path('/proc')/str(record['pid'])/'cmdline').read_bytes().split(b'\0')
                        role='producer' if b'--stimulus' in argv else 'observer'
                        if safe.identity(record['pid'])==record:processes[role]=dict(record)
                    except OSError:pass
            if 'producer' in processes and not positive:
                count=sum(str(r.get('properties',{}).get('application.process.id',''))==str(processes['producer']['pid']) for r in inventory('sink-inputs',env))
                if count>1:raise RuntimeError('multiple exact own producer PID playback inputs')
                if count==1:result['positive_own_pid_inputs']={'count':count,'monotonic':time.monotonic()};positive=True
            if time.monotonic()>=next_sample:
                result['samples'].append({'monotonic':time.monotonic(),'owned_tree':safe.owned_tree_sample(children,tracked,scopes)})
                next_sample=time.monotonic()+5
            time.sleep(.05)
        result['observer_rc']=children[0].returncode;result['producer_rc']=children[1].returncode
    except BaseException as error:result['error']=f'{type(error).__name__}: {error}'
    finally:
        result['pins']=[r for _,r in tracked.values()];result.update(safe.cleanup_owned(children,tracked,scopes,env))
        for fd,_ in root_pins:os.close(fd)
        try:
            owner=module_identity(inventory('sinks',env),inventory('modules',env),name,module)
            if owner is not None:subprocess.run(['pactl','unload-module',str(owner)],env=env,check=True,capture_output=True,timeout=3)
            if module_identity(inventory('sinks',env),inventory('modules',env),name,module) is not None:raise RuntimeError('own sink remains')
            if set(processes)!= {'observer','producer'}:raise RuntimeError('actual immutable observer/producer PIDs not observed')
            result['processes']=processes
            inputs=inventory('sink-inputs',env)
            result['final_own_pid_inputs']={role:sum(str(r.get('properties',{}).get('application.process.id',''))==str(record['pid']) for r in inputs) for role,record in processes.items()}
            result['defaults_after']=defaults(env);result['protected_after']=protected()
            if result['defaults_after']!=device_before or result['protected_after']!=before:raise RuntimeError('defaults/protected identities changed')
        except BaseException as error:result['postcondition_error']=str(error)
        result['wall_seconds']=time.monotonic()-started
        try:
            rows=[json.loads(line) for line in log.read_text().splitlines() if line.strip()]
            producer_rows=[json.loads(line) for line in producer_log.read_text().splitlines() if line.strip()]
            analysis=analyze(rows,producer_rows)
            if result.get('producer_rc')!=0:
                classification=producer_stop_classification(producer_rows,(args.output/'trace.log').read_text(errors='replace'),args.duration)
                analysis['producer_nonzero_classification']=classification
                if classification['classification']=='unforced_or_unknown_stop':
                    analysis['unknown'].append('producer operational/unforced-or-unknown stop; subsequent quiet is not natural authored quiet')
                    if analysis['status']!='FLAG':analysis['status']='UNKNOWN'
            safe.save(args.output/'analysis.json',analysis)
        except (OSError,ValueError,KeyError,TypeError) as error:result['analysis_error']=str(error)
        if (result.get('observer_rc')==0 and result.get('producer_rc')==0 and result.get('positive_own_pid_inputs')
                and result.get('final_own_pid_inputs')=={'observer':0,'producer':0}
                and not result['cleanup_errors'] and not result['owned_descendant_leaks'] and not result.get('postcondition_error') and not result.get('error')):
            result['status']='COMPLETED_ORACLE_SEPARATE'
        safe.save(args.output/'census.json',result)
    return 0 if result['status']=='COMPLETED_ORACLE_SEPARATE' else 1


def main():
    p=argparse.ArgumentParser(description=__doc__);p.add_argument('--binary',type=Path,required=True);p.add_argument('--sha256',required=True)
    p.add_argument('--output',type=Path,required=True);p.add_argument('--duration',type=int,choices=range(60,121),default=120);p.add_argument('--run',action='store_true');a=p.parse_args()
    if not re.fullmatch('[0-9a-f]{64}',a.sha256):p.error('expected immutable SHA256 required')
    a.binary=a.binary.resolve(strict=True)
    if safe.fingerprint(a.binary)!=a.sha256:p.error('immutable binary SHA mismatch')
    a.output=a.output.resolve()
    if not a.output.is_relative_to(safe.ROOT/'artifacts') or a.output.exists():p.error('unique ignored artifacts directory required')
    if not a.run:print('DRY RUN: same750/3000 tone60..120s, timeout135+3s, own sink/cleanup; no native');return 0
    os.umask(0o077);a.output.mkdir(parents=True);return run(a)


if __name__=='__main__':raise SystemExit(main())
