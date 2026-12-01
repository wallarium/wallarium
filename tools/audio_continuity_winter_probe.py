#!/usr/bin/python3
"""Thin Winter300/observer310 composition. No native without a frozen approved receipt.

Only approved format-specific thresholds are recorded; no phase alignment is invented.
"""
import argparse
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import time

import audio_daily_probe as safe
from audio_daily_video_session_probe import defaults, inventory, protected
from audio_continuity_probe import capture_ms


def module_identity(sinks,modules,name,expected):
    owned=[r for r in sinks if r.get('name')==name];needle='sink_name='+name;candidates=[]
    for row in modules:
        argument=row.get('argument')
        if argument is None:argument=''
        if not isinstance(argument,str):raise ValueError('invalid module arguments')
        if needle in argument:candidates.append((row,argument))
    if not owned:
        if candidates:raise ValueError('module mention without own sink')
        return None
    if len(owned)!=1 or len(candidates)!=1:raise ValueError('ambiguous own sink/module')
    owner=owned[0].get('owner_module');row,argument=candidates[0]
    if (type(owner) is not int or not 0<=owner<=4294967295 or owner!=expected or row.get('name')!='module-null-sink'
            or '\n' in argument or '\r' in argument or argument.split()!=[needle,'format=float32le','rate=48000','channels=2']):
        raise ValueError('fresh own F32 module identity differs from saved load ID/canonical args')
    return owner


def fresh_run(rows,threshold):
    first=None;last=None;count=0;confirmed=None
    for row in rows:
        if row.get('event')!='spectrum':continue
        try:t=capture_ms(row);key=(row['generation'],row['sequence']);rms=row['rms'];age=row['capture_age_ms']
        except (KeyError,ValueError,TypeError):first=None;last=None;count=0;confirmed=None;continue
        if last and key==last[0]:continue
        valid=(row.get('state')=='Fresh' and isinstance(age,(float,int)) and 0<=age<=100 and len(rms)==2
               and all(isinstance(v,(float,int)) and math.isfinite(v) and v>=threshold for v in rms)
               and (last is None or (key[0]==last[0][0] and key[1]==last[0][1]+1 and 0<t-last[1]<=100)))
        if valid:
            first=t if first is None else first;count+=1
            if count>=13 and t-first>=500:confirmed={'first_capture_ms':first,'last_capture_ms':t,'unique_windows':count}
        else:first=None;count=0;confirmed=None
        last=(key,t)
    return confirmed


def rows_from(path):
    if not path.exists():return []
    lines=path.read_text().splitlines();rows=[]
    for i,line in enumerate(lines):
        try:rows.append(json.loads(line))
        except ValueError:
            if i<len(lines)-1:raise
    return rows


def approved_receipt(receipt,hashes,envelope):
    if (receipt.get('schema')!=1 or receipt.get('status')!='approved' or receipt.get('workload')!='winter300'
            or receipt.get('duration_seconds')!=300 or receipt.get('master_cli_percent')!=20
            or receipt.get('combined_gain')!=envelope.get('gain',{}).get('combined')
            or receipt.get('hashes')!=hashes):raise ValueError('preregistration provenance/workload/gain mismatch')
    profiles=receipt.get('format_profiles')
    if not isinstance(profiles,list) or not profiles:raise ValueError('approved format mapping missing')
    for profile in profiles:
        for key in ('sink_sample_specification','monitor_sample_specification'):
            if not re.fullmatch(r'float32le 2ch 48000Hz',profile.get(key,'')):
                raise ValueError('unknown approved sample format')
        for key in ('epsilon','rms_floor'):
            values=profile.get(key)
            if (not isinstance(values,list) or len(values)!=2 or any(type(v) not in (int,float) or not math.isfinite(v)
                    or (v<0 if key=='epsilon' else v<=0) for v in values)):raise ValueError('invalid approved epsilon/floors')
        quiet=profile.get('quiet_threshold')
        if type(quiet) not in (int,float) or not math.isfinite(quiet) or not 0<quiet<min(profile['rms_floor']):
            raise ValueError('approved quiet threshold must be positive and below both proven floors')
        if not isinstance(profile.get('proof'),str) or not profile['proof'].strip():raise ValueError('approved format proof missing')
    return receipt


def route_metadata(row):
    if (row.get('channel_map')!='front-left,front-right' or row.get('mute') is not False
            or not re.fullmatch(r'float32le 2ch 48000Hz',row.get('sample_specification',''))):
        raise ValueError('actual route format/channelmap/mute unsupported')
    volume=row.get('volume')
    if not isinstance(volume,dict) or set(volume)!= {'front-left','front-right'}:raise ValueError('actual stereo gain fields missing')
    if any(type(volume[c].get('value')) is not int or volume[c]['value']!=65536 for c in volume):
        raise ValueError('actual sink/source gain not unity65536; refuse changing it')
    return {'sample_specification':row['sample_specification'],'channel_map':row['channel_map'],'mute':False,
            'volume':{c:{'value':volume[c]['value'],'value_percent':volume[c].get('value_percent')} for c in volume}}


def monitor_binding(sink,source,name,owner):
    if (sink.get('name')!=name or source.get('name')!=name+'.monitor'
            or sink.get('monitor_source')!=source.get('name') or source.get('monitor_source')!=name
            or type(sink.get('owner_module')) is not int or sink['owner_module']!=owner
            or type(source.get('owner_module')) is not int or source['owner_module']!=owner
            or source.get('properties',{}).get('device.class')!='monitor'):
        raise ValueError('exact reciprocal own monitor names/module/class binding missing')


def select_profile(receipt,sink,monitor):
    sm=route_metadata(sink);mm=route_metadata(monitor)
    found=[profile for profile in receipt['format_profiles']
           if profile['sink_sample_specification']==sm['sample_specification']
           and profile['monitor_sample_specification']==mm['sample_specification']]
    if len(found)!=1:raise ValueError('actual sink/source format pair not uniquely approved; no engine launched')
    return {'sink':sm,'monitor':mm,'selected_profile':found[0]}


def quiet_report(rows,profile,start,end):
    out={'all_single_below_threshold':{'left':0,'right':0,'both':0},'conditional_quiet_runs':[],
         'unknown':[],'scored_start_monotonic':start,'scored_end_monotonic':end,
         'end_coverage':'UNKNOWN: last healthy progress witness only, exact stop request unavailable',
         'server_residual':'<=1e-5 ENGINEERING ASSUMPTION, not an API guarantee','observations':[]}
    previous=None;quiet_first=None;quiet_last=None;emitted=False;offset=None
    for candidate in rows:
        try:
            if candidate.get('captured_unix_ns_estimate') is not None:
                offset=capture_ms(candidate)/1000-float(candidate['captured_unix_ns_estimate'])/1e9;break
        except (ValueError,TypeError):pass
    for i,row in enumerate(rows):
        entry={'raw':row,'source_phase':'UNKNOWN; phase-free approved minima only'};out['observations'].append(entry)
        rms=row.get('rms',[])
        valid_rms=len(rms)==2 and all(isinstance(v,(float,int)) and math.isfinite(v) and v>=0 for v in rms)
        if row.get('state')=='Fresh' and valid_rms:
            low=[v<profile['quiet_threshold'] for v in rms];entry['below_approved_threshold']=low
            for name,value in [('left',low[0]),('right',low[1]),('both',all(low))]:out['all_single_below_threshold'][name]+=int(value)
        try:t=capture_ms(row)/1000
        except (ValueError,TypeError):
            observed=float(row['now_unix_ns'])/1e9+offset if offset is not None and row.get('now_unix_ns') else None
            if start is not None and observed is not None and observed<start:entry['classification']='excluded_startup'
            elif end is not None and observed is not None and observed>end:entry['classification']='unbounded_shutdown_tail'
            else:
                entry['coverage']='UNKNOWN invalid capture';out['unknown'].append({'index':i,'reason':'invalid capture in scored/unknown location'})
            previous=None;quiet_first=None;continue
        if start is None or t<start:entry['classification']='excluded_startup';continue
        if end is None or t>end:entry['classification']='unbounded_shutdown_tail';continue
        entry['classification']='scored';key=(row.get('generation'),row.get('sequence'));problems=[]
        if previous and key==previous[0]:entry['classification']='duplicate_not_counted';continue
        age=row.get('capture_age_ms')
        if row.get('state')!='Fresh' or not valid_rms:problems.append('nonFresh/invalid RMS')
        if not isinstance(age,(int,float)) or not 0<=age<=100:problems.append('capture age>100ms/invalid')
        if previous and (key[0]!=previous[0][0] or key[1]!=previous[0][1]+1 or not 0<t-previous[1]<=.1):problems.append('sequence/generation/nonmonotonic/capturegap>100ms')
        previous=(key,t)
        if problems:
            out['unknown'].append({'index':i,'reasons':problems});quiet_first=None;emitted=False;continue
        if all(v<profile['quiet_threshold'] for v in rms):
            quiet_first=t if quiet_first is None else quiet_first;quiet_last=t
            if t-quiet_first>=.2 and not emitted:
                out['conditional_quiet_runs'].append({'first_capture':quiet_first,'confirmed_capture':t,'observed_span_seconds':t-quiet_first});emitted=True
        else:quiet_first=None;quiet_last=None;emitted=False
    out['verdict']='CONDITIONAL_QUIET_FLAG' if out['conditional_quiet_runs'] else ('UNKNOWN' if out['unknown'] else 'NO_CONDITIONAL_QUIET_IN_SCOPED_WITNESS_SPAN')
    return out


def run(args,receipt):
    env=dict(os.environ,WLR_AUDIO_CONTINUITY_TRACE='1',WLR_AUDIO_TRACE='1');safe.REGISTRY=None
    name=f'wlr_audio_test_continuity_winter_{os.getpid()}_{time.monotonic_ns()}'
    result={'status':'FAIL','hashes':args.hashes,'preregistration_sha256':args.preregistration_sha256,
            'sink':name,'protected_before':protected(),'defaults_before':defaults(env),'native_census':[],'screenshots':{}}
    children=[];tracked={};scopes={};module=None;engine=None;niri=None;profile=None
    started=time.monotonic();deadline=started+350
    journal_before=set((safe.ROOT/'artifacts/audio-daily').glob('supervisor-*.json'))
    monitor_path=args.output/'monitor.jsonl'
    def retain():
        safe.remember_descendants(children,tracked);safe.remember_scopes(tracked,scopes,env)
    def census():
        if engine:
            try:
                if safe.identity(engine['pid'])!=engine:raise RuntimeError('engine PID identity changed; refuse unrelated input census')
            except ProcessLookupError:pass
            except FileNotFoundError:pass
        own_inputs=[row for row in inventory('sink-inputs',env) if engine and str(row.get('properties',{}).get('application.process.id',''))==str(engine['pid'])]
        count=len(own_inputs)
        snapshot={'monotonic':time.monotonic(),'engine_pid':engine['pid'] if engine else None,'inputs':count}
        result['native_census'].append(snapshot)
        if count==1:
            snapshot['own_input']={key:own_inputs[0].get(key) for key in ('index','sink','sample_specification','channel_map','volume','mute')}
            snapshot['validated_route']=route_metadata(own_inputs[0])
            if own_inputs[0].get('sink')!=setup['own_sink_index']:raise RuntimeError('own playback input moved away from exact test sink')
        if count>1:raise RuntimeError('exact own engine has overlapping playback inputs')
        return count
    try:
        module_identity(inventory('sinks',env),inventory('modules',env),name,None)
        value=subprocess.check_output(['pactl','load-module','module-null-sink','sink_name='+name,'format=float32le','rate=48000','channels=2'],env=env,timeout=3,text=True).strip()
        if not value.isdigit():raise ValueError('invalid own module load ID')
        module=int(value);result['saved_load_id']=module
        sinks=inventory('sinks',env);modules=inventory('modules',env)
        module_identity(sinks,modules,name,module)
        own=[row for row in sinks if row.get('name')==name]
        sources=[row for row in inventory('sources',env) if row.get('name')==name+'.monitor']
        safe.save(args.output/'pre-engine-binding.json',{
            'sink':[{key:row.get(key) for key in ('name','owner_module','monitor_source','sample_specification','channel_map','volume','mute')} for row in own],
            'monitor':[{key:row.get(key) for key in ('name','owner_module','monitor_source','properties','sample_specification','channel_map','volume','mute')} for row in sources]})
        if len(own)!=1 or len(sources)!=1:raise ValueError('own sink/monitor not unique')
        monitor_binding(own[0],sources[0],name,module)
        inputs=inventory('sink-inputs',env)
        setup={role:{key:row.get(key) for key in ('sample_specification','channel_map','volume','mute')}
               for role,row in [('sink',own[0]),('monitor',sources[0])]}
        setup.update(monotonic=time.monotonic(),own_sink_index=own[0]['index'],own_monitor_index=sources[0]['index'],
                     exact_runner_pid_inputs=sum(str(row.get('properties',{}).get('application.process.id',''))==str(os.getpid()) for row in inputs),
                     own_sink_inputs=sum(row.get('sink')==own[0]['index'] for row in inputs),engine_state='not_started',observer_state='not_started')
        safe.save(args.output/'pre-engine-route.json',setup) # Must precede every engine/observer spawn.
        setup.update(select_profile(receipt,own[0],sources[0]));profile=setup['selected_profile']
        safe.save(args.output/'pre-engine-route.json',setup)
        if setup['exact_runner_pid_inputs'] or setup['own_sink_inputs']:raise RuntimeError('pre-engine own route/PID census not zero')
        command=[sys.executable,str(safe.ROOT/'tools/audio_daily_probe.py'),'--engine',str(args.engine),'--project',str(args.project),
                 '--assets',str(args.assets),'--duration','300','--fps','30','--engine-arg=--audio-sink='+name,'--engine-arg=--audio-volume=20','--run']
        result['driver_command']=command
        with (args.output/'driver.log').open('wb') as log:driver=subprocess.Popen(command,env=env,stdout=log,stderr=subprocess.STDOUT)
        children.append(driver);until=min(deadline,time.monotonic()+15)
        while time.monotonic()<until:
            if driver.poll() is not None:raise RuntimeError('finite300 driver exited before journal readiness')
            for path in set((safe.ROOT/'artifacts/audio-daily').glob('supervisor-*.json'))-journal_before:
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
        if engine is None:raise RuntimeError('exact driver-owned engine/niri not discovered')
        if safe.identity(engine['pid'])!=engine or safe.identity(niri['pid'])!=niri:raise RuntimeError('journal exact identity changed')
        retain();result.update(engine=engine,niri=niri)
        entries=(Path('/proc')/str(engine['pid'])/'environ').read_bytes().split(b'\0')
        selected={e.split(b'=',1)[0].decode():e.split(b'=',1)[1].decode() for e in entries if b'=' in e}
        nested=dict(env,NIRI_SOCKET=selected['NIRI_SOCKET'],WAYLAND_DISPLAY=selected['WAYLAND_DISPLAY'])
        if not safe.owned_socket_peer(Path(nested['NIRI_SOCKET']),niri) or safe.identity(niri['pid'])!=niri:raise RuntimeError('owned nested IPC fence failed')
        engine_ready=time.monotonic();result['engine_ready_observed_monotonic']=engine_ready
        command=['/usr/bin/timeout','--signal=TERM','--kill-after=3s','320s',str(args.observer),'--monitor',name+'.monitor','--duration','310']
        result['observer_command']=command
        with monitor_path.open('wb') as out,(args.output/'observer.err').open('wb') as err:observer=subprocess.Popen(command,env=env,stdout=out,stderr=err)
        children.append(observer);retain()
        startup_until=min(deadline,engine_ready+5);readiness=None
        while time.monotonic()<startup_until:
            retain();readiness=fresh_run(rows_from(monitor_path),profile['quiet_threshold'])
            if readiness and census()==1:break
            if driver.poll() is not None or observer.poll() is not None:raise RuntimeError('finite processes exited before startup readiness')
            time.sleep(.05)
        if not readiness or time.monotonic()>startup_until:raise RuntimeError('13Fresh500ms positive readiness not confirmed within5s after engine known')
        result['readiness']={**readiness,'confirmed_monotonic':time.monotonic()}
        captures=[(30,'early'),(270,'late')];next_census=0;next_resource=0;positive=False
        with (args.output/'resources.jsonl').open('w') as samples:
            while time.monotonic()<deadline and (driver.poll() is None or observer.poll() is None):
                retain();now=time.monotonic()
                if now>=next_census:
                    count=census();positive=positive or count==1;next_census=now+1
                if now>=next_resource:
                    samples.write(json.dumps({'monotonic':now,'owned_tree':safe.owned_tree_sample(children,tracked,scopes)})+'\n');samples.flush();next_resource=now+5
                if captures and now>=engine_ready+captures[0][0]:
                    offset,label=captures.pop(0)
                    if safe.identity(niri['pid'])!=niri or not safe.owned_socket_peer(Path(nested['NIRI_SOCKET']),niri):raise RuntimeError('own screenshot peer identity changed')
                    audit={'requested_monotonic':time.monotonic(),'planned_offset_seconds':offset}
                    result['screenshots'][label]=audit
                    safe.screenshot_action(nested,args.output/(label+'.png'),audit)
                    audit['reply_completed_monotonic']=time.monotonic()
                time.sleep(.1)
        if driver.poll() is None or observer.poll() is None:raise RuntimeError('350s composition deadline exceeded')
        result.update(driver_rc=driver.returncode,observer_rc=observer.returncode)
        if driver.returncode or observer.returncode or not positive:raise RuntimeError('finite helper/observer failed or exact native input never positive')
        result['status']='COMPLETED_CONDITIONAL_ORACLE_REQUIRED'
    except BaseException as error:result['error']=f'{type(error).__name__}: {error}'
    finally:
        try:retain()
        except BaseException as error:result['discovery_cleanup_error']=str(error)
        result['pins']=[row for _,row in tracked.values()];result.update(safe.cleanup_owned(children,tracked,scopes,env))
        try:
            owner=module_identity(inventory('sinks',env),inventory('modules',env),name,module)
            if owner is not None:subprocess.run(['pactl','unload-module',str(owner)],env=env,check=True,capture_output=True,timeout=3)
            if module_identity(inventory('sinks',env),inventory('modules',env),name,module) is not None:raise RuntimeError('own module remains')
            result['final_own_pid_inputs']=census() if engine else 0
            result['defaults_after']=defaults(env);result['protected_after']=protected()
            if result['final_own_pid_inputs'] or result['defaults_after']!=result['defaults_before'] or result['protected_after']!=result['protected_before']:raise RuntimeError('defaults/protected/native cleanup postcondition failed')
        except BaseException as error:result['postcondition_error']=str(error)
        try:
            rows=rows_from(monitor_path)
            driver_lines=(args.output/'driver.log').read_text().splitlines()
            driver_report=Path(driver_lines[0]).resolve() if driver_lines else None
            end=None;last_progress=None
            if driver_report and driver_report.is_relative_to(safe.ROOT/'artifacts/audio-daily'):
                engine_log=driver_report/'engine.log';result['engine_log']=str(engine_log)
                if engine_log.exists():
                    for line in engine_log.read_text().splitlines():
                        match=re.search(r'observation_after=(Instant \{ tv_sec: [0-9]+, tv_nsec: [0-9]+ \})',line)
                        if match:
                            last_progress=capture_ms({'captured_at_monotonic':match[1]})/1000
                            if 'state=Playing recovering=false' in line:end=last_progress
            if profile:
                unhealthy_tail=last_progress is not None and (end is None or last_progress-end>.1)
                analysis=quiet_report(rows,profile,result.get('readiness',{}).get('confirmed_monotonic'),last_progress if unhealthy_tail else end)
                if unhealthy_tail:
                    analysis['unknown'].append('progress after last healthy witness; early fault cannot shrink scored span')
                    if not analysis['conditional_quiet_runs']:analysis['verdict']='UNKNOWN'
                safe.save(args.output/'conditional-observations.json',{'selected_approved_profile':profile,**analysis})
        except BaseException as error:result['analysis_error']=str(error)
        result['wall_seconds']=time.monotonic()-started
        if result['cleanup_errors'] or result['owned_descendant_leaks'] or result.get('postcondition_error') or result.get('discovery_cleanup_error'):result['status']='FAIL'
        safe.save(args.output/'census.json',result)
    return 0 if result['status']=='COMPLETED_CONDITIONAL_ORACLE_REQUIRED' else 1


def main():
    p=argparse.ArgumentParser(description=__doc__)
    for name in ('engine','observer','envelope','package','preregistration'):
        p.add_argument('--'+name,type=Path,required=True);p.add_argument('--'+name+'-sha256',required=True)
    for name in ('project','assets','output'):p.add_argument('--'+name,type=Path,required=True)
    p.add_argument('--run',action='store_true');a=p.parse_args()
    if not a.run:print('DRY RUN: frozen approved format receipt required before any mutation;300driver/310observer, no native');return 0
    for name in ('engine','observer','envelope','package','preregistration'):
        path=getattr(a,name).resolve(strict=True);setattr(a,name,path)
        if safe.fingerprint(path)!=getattr(a,name+'_sha256'):p.error('immutable '+name+' SHA mismatch')
    envelope=json.loads(a.envelope.read_text())
    if envelope['source']['package_sha256']!=a.package_sha256:p.error('package differs from envelope source')
    a.hashes={name:getattr(a,name+'_sha256') for name in ('engine','observer','envelope','package')}
    receipt=approved_receipt(json.loads(a.preregistration.read_text()),a.hashes,envelope)
    a.project=a.project.resolve(strict=True);a.assets=a.assets.resolve(strict=True);a.output=a.output.resolve()
    if a.package!=(a.project/'scene.pkg').resolve(strict=True):p.error('package must be this exact project scene.pkg')
    if not a.output.is_relative_to(safe.ROOT/'artifacts') or a.output.exists():p.error('unique ignored artifacts output required')
    os.umask(0o077);a.output.mkdir(parents=True);return run(a,receipt)


if __name__=='__main__':raise SystemExit(main())
