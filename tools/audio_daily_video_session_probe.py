#!/usr/bin/python3
"""Bounded wrapper for exactly the existing ignored Video AD05/06 test; dry-run default."""
import argparse
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import time

import audio_daily_probe as safe

TEST = 'video::audio_tests::recovery_tests::automatic_session_gap_recovers_ordered_pixels_and_monitor_then_stops_missing_route'


def defaults(env):
    return {kind:subprocess.check_output(['pactl','get-default-'+kind],env=env,timeout=3,text=True).strip()
            for kind in ('sink','source')}


def inventory(kind,env):
    value=json.loads(subprocess.check_output(['pactl','-f','json','list',kind],env=env,timeout=3))
    if not isinstance(value,list) or any(not isinstance(row,dict) for row in value):
        raise ValueError('structured inventory must be list of objects')
    return value


def module_identity(sinks,modules,name,expected):
    """Module JSON has no index: bind numeric sink owner to one canonical module."""
    owned=[row for row in sinks if row.get('name')==name]
    needle='sink_name='+name
    candidates=[]
    for row in modules:
        argument=row.get('argument')
        if argument is None:argument=''
        if not isinstance(argument,str):raise ValueError('invalid module arguments')
        if needle in argument:candidates.append((row,argument))
    if not owned:
        if candidates:raise ValueError('own sink absent but own module mention remains; refuse unload')
        return None
    if len(owned)!=1 or len(candidates)!=1:raise ValueError('ambiguous own sink/module; refuse unload')
    owner=owned[0].get('owner_module')
    if type(owner) is not int or not 0<=owner<=4294967295 or owner!=expected:
        raise ValueError('own sink numeric owner differs from saved load ID; refuse unload')
    row,argument=candidates[0]
    if row.get('name')!='module-null-sink' or '\n' in argument or '\r' in argument or argument.split()!=[needle,'rate=48000','channels=2']:
        raise ValueError('own module canonical identity changed; refuse unload')
    return owner


def cleanup_sink(pid,raw_log,env):
    name=f'wlr_audio_test_session_recovery_{pid}'
    loaded=re.findall(r'AD05 owned-route loaded sink='+re.escape(name)+r' module=([0-9]+) pid='+str(pid)+r'(?:\s|$)',raw_log)
    sinks=inventory('sinks',env);modules=inventory('modules',env)
    expected=int(loaded[-1]) if loaded else None
    # No cached ID unload: both fresh structured lists must bind owner+canonical args.
    owner=module_identity(sinks,modules,name,expected)
    audit={'name':name,'saved_load_id':expected,'fresh_verified_owner':owner,'unloaded':False}
    if owner is not None:
        subprocess.run(['pactl','unload-module',str(owner)],env=env,check=True,capture_output=True,timeout=3)
        audit['unloaded']=True
    fresh_sinks=inventory('sinks',env);fresh_modules=inventory('modules',env)
    if module_identity(fresh_sinks,fresh_modules,name,expected) is not None:
        raise ValueError('verified own module still present after cleanup')
    # Filter by exact test process identity, independently of sink, so moved inputs count too.
    audit['own_pid_inputs']=sum(str(row.get('properties',{}).get('application.process.id',''))==str(pid)
                                for row in inventory('sink-inputs',env))
    if audit['own_pid_inputs']:
        raise ValueError(f'exact test PID still has {audit["own_pid_inputs"]} native inputs including moved streams')
    return audit


def exact_test_passed(raw_log):
    starts = list(re.finditer(r'^test (\S+) \.\.\.([^\n]*)$', raw_log, re.MULTILINE))
    summaries = list(re.finditer(r'^test result: ok\. 1 passed; 0 failed;[^\n]*$', raw_log, re.MULTILINE))
    if (len(starts) != 1 or starts[0].group(1) != TEST or len(summaries) != 1
            or len(re.findall(r'^running 1 test[ \t]*$', raw_log, re.MULTILINE)) != 1
            or re.search(r'^running 0 tests[ \t]*$', raw_log, re.MULTILINE)):
        return False
    start, summary = starts[0], summaries[0]
    if start.group(2).strip() == 'ok':
        return start.end() < summary.start()
    # --nocapture interleaves diagnostics after the named start; libtest then
    # prints its successful completion on a standalone line.
    completions = list(re.finditer(r'^ok[ \t]*$', raw_log, re.MULTILINE))
    return len(completions) == 1 and start.start() < completions[0].start() < summary.start()


def protected():
    result={str(pid):safe.identity(pid) for pid in safe.PROTECTED}
    if any(record['starttime']!=2530154 for record in result.values()):
        raise RuntimeError('protected original wallpaper starttime mismatch')
    return result


def run(args):
    env=dict(os.environ,WLR_AUDIO_TEST_SINK='wlr_audio_test_ad0506_slot',WLR_AUDIO_TRACE='1')
    safe.REGISTRY=None
    before=protected();default_before=defaults(env)
    command=['/usr/bin/timeout','--signal=TERM','--kill-after=3s','55s',str(args.binary),
             '--exact',TEST,'--ignored','--nocapture','--test-threads=1']
    report={'status':'FAIL','command':command,'binary_sha256':args.sha256,
            'protected_before':before,'defaults_before':default_before,'samples':[]}
    children=[];tracked={};scopes={};root_pin=None;test_record=None;started=time.monotonic()
    log_path=args.output.with_suffix('.log');census=args.output.with_suffix('.json')
    try:
        with log_path.open('wb') as log:
            child=subprocess.Popen(command,env=env,start_new_session=True,stdout=log,stderr=subprocess.STDOUT)
        children.append(child)
        root_record=safe.identity(child.pid)
        root_pin=safe.pin_discovered(root_record,lambda current:current['ppid']==os.getpid())
        if root_pin is None:raise RuntimeError('timeout root identity pin failed')
        report['root']=root_record
        deadline=started+62;next_sample=started
        while child.poll() is None:
            if time.monotonic()>deadline:raise RuntimeError('wrapper observation deadline exceeded')
            safe.remember_descendants(children,tracked)
            safe.remember_scopes(tracked,scopes,env)
            for fd,record in tracked.values():
                if record['exe']==str(args.binary):
                    if test_record and test_record['pid']!=record['pid']:raise RuntimeError('multiple immutable test processes')
                    test_record=dict(record)
            if time.monotonic()>=next_sample:
                report['samples'].append({'elapsed':time.monotonic()-started,'owned_tree':safe.owned_tree_sample(children,tracked,scopes)})
                next_sample=time.monotonic()+1
            time.sleep(.05)
        report['rc']=child.returncode
        report['exact_one_named_test_passed']=exact_test_passed(log_path.read_text(errors='replace'))
        if child.returncode==0 and report['exact_one_named_test_passed']:
            report['status']='TEST_RETURNED_ZERO'
        elif child.returncode==0:
            report['error']='rc0 without exactly one accepted named test pass; refuse false green'
    except BaseException as error:
        report['error']=f'{type(error).__name__}: {error}'
    finally:
        report['pins']=[record for _,record in tracked.values()]
        report.update(safe.cleanup_owned(children,tracked,scopes,env))
        if root_pin:os.close(root_pin[0])
        try:
            if test_record is None:
                raise RuntimeError('actual immutable test PID not observed; refuse sink cleanup inference')
            report['test']=test_record
            report['sink_cleanup']=cleanup_sink(test_record['pid'],log_path.read_text(errors='replace'),env)
        except BaseException as error:
            report['sink_cleanup_error']=f'{type(error).__name__}: {error}'
        try:
            report['defaults_after']=defaults(env);report['protected_after']=protected()
            if report['defaults_after']!=default_before or report['protected_after']!=before:
                report['postcondition_error']='default devices or protected identities changed'
        except BaseException as error:report['postcondition_error']=str(error)
        report['wall_seconds']=time.monotonic()-started
        if report['cleanup_errors'] or report['owned_descendant_leaks'] or report.get('sink_cleanup_error') or report.get('postcondition_error'):
            report['status']='FAIL'
        safe.save(census,report)
    return 0 if report['status']=='TEST_RETURNED_ZERO' else 1


def main():
    p=argparse.ArgumentParser(description=__doc__);p.add_argument('--binary',type=Path,required=True)
    p.add_argument('--sha256',required=True);p.add_argument('--output',type=Path,required=True);p.add_argument('--run',action='store_true');a=p.parse_args()
    if not re.fullmatch('[0-9a-f]{64}',a.sha256):p.error('expected lowercase SHA256 required')
    a.binary=a.binary.resolve(strict=True)
    if safe.fingerprint(a.binary)!=a.sha256:p.error('immutable test binary SHA mismatch')
    a.output=a.output.resolve()
    if not a.output.is_relative_to(safe.ROOT/'artifacts'):p.error('output stem must be inside ignored artifacts/')
    if a.output.suffix:p.error('output must be a stem without suffix')
    if a.output.with_suffix('.log').exists() or a.output.with_suffix('.json').exists():p.error('refuse overwriting evidence')
    if not a.run:print('DRY RUN: exact ignored AD05/06, timeout55+3s, own cleanup12s; no native');return 0
    a.output.parent.mkdir(parents=True,exist_ok=True);os.umask(0o077)
    return run(a)


if __name__=='__main__':raise SystemExit(main())
