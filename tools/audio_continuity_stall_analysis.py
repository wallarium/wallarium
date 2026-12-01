#!/usr/bin/python3
"""CPU-only retained-observation report; never launches native or rewrites evidence.

Matched recovery is measured, not graded by the later reserve's zero-deficit target.
Reserve includes every intentional stall in scoring; unknown shutdown tail stays UNKNOWN.
"""
import argparse
import json
import math
from pathlib import Path
import re

from audio_continuity_probe import capture_ms, correct_bands, correct_tone, EXPECTED_RMS, WINDOW_MS
from audio_continuity_stall_probe import ready_window
import audio_daily_probe as safe

INSTANT=r'Instant \{ tv_sec: [0-9]+, tv_nsec: [0-9]+ \}'


def report(audit,rows,engine_log,phase='matched'):
    events=[];generation=None;healthy=[]
    for line_no,line in enumerate(engine_log.splitlines(),1):
        if line.startswith('audio-continuity-native '):
            match=re.search(r'generation=([0-9]+)',line)
            if match:generation=int(match[1])
        match=re.search(r'event=(underflow|first-uncork|retired-success|create-attempt) at=('+INSTANT+r')',line)
        if match:events.append({'event':match[1],'monotonic':capture_ms({'captured_at_monotonic':match[2]})/1000,
                                'native_generation_context':generation,'line':line_no,'raw':line})
        match=re.search(r'observation_after=('+INSTANT+r')',line)
        if match and 'state=Playing recovering=false' in line:
            healthy.append({'monotonic':capture_ms({'captured_at_monotonic':match[1]})/1000,'line':line_no,'raw':line})
    start=audit['ready']['confirmed_monotonic'];end=healthy[-1]['monotonic'] if healthy else None
    out={'phase':phase,'scored_start_monotonic':start,'scored_end_monotonic':end,
         'end_basis':'last explicit healthy Playing/nonrecovering witness, not a stop-request timestamp',
         'tail_coverage':'UNKNOWN: exact normal stop request absent; later raw observations retained unscored',
         'raw_driver_status':audit.get('status'),'injections':audit.get('injections',[]),
         'events':events,'last_healthy_witness':healthy[-1] if healthy else None,
         'flags':[],'unknown':[],'observations':[],'max_adjacent_sum_D_ms':[0.,0.]}
    if end is None or end<=start:out['unknown'].append('missing healthy witness after readiness')
    previous=None;clock_offset=None
    for row in rows:
        if row.get('state')=='Fresh' and row.get('captured_unix_ns_estimate') is not None:
            try:clock_offset=capture_ms(row)/1000-float(row['captured_unix_ns_estimate'])/1e9;break
            except (ValueError,TypeError):pass
    for index,row in enumerate(rows):
        observation={'index':index,'raw':row,'classification':'non-spectrum'};out['observations'].append(observation)
        if row.get('event')!='spectrum':continue
        try:
            observed=float(row['now_unix_ns'])/1e9+clock_offset if clock_offset is not None else None
            stamp=capture_ms(row)/1000
            observation.update(captured_monotonic=stamp,observed_monotonic_estimate=observed)
        except (KeyError,ValueError,TypeError):
            observed=(float(row['now_unix_ns'])/1e9+clock_offset) if clock_offset is not None and row.get('now_unix_ns') else None
            observation['classification']='invalid_capture'
            if observed is not None and end is not None and start<=observed<=end:
                out['unknown'].append({'index':index,'reason':'scored missing/invalid capture'});previous=None
            continue
        reference=stamp if row.get('state')=='Fresh' else observed
        if reference is None or reference<start:observation['classification']='excluded_startup';continue
        if end is None or reference>end:observation['classification']='unbounded_shutdown_tail';continue
        observation['classification']='scored_all_intentional_included'
        observation['intentional_overlap']=[i for i,a in enumerate(audit.get('injections',[]))
                  if 'CONT_completed_monotonic' in a and stamp>=a['STOP_requested_monotonic']
                  and stamp-WINDOW_MS/1000<=a['CONT_completed_monotonic']]
        key=(row.get('generation'),row.get('sequence'));problems=[]
        if previous and key==previous[0]:observation['classification']='duplicate_not_counted';continue
        if row.get('state')!='Fresh':problems.append('nonFresh')
        age=row.get('capture_age_ms')
        if not isinstance(age,(int,float)) or not 0<=age<=100:problems.append('capture age outside100ms')
        if previous:
            old,old_stamp,_=previous
            if key[0]!=old[0]:problems.append('generation changed')
            if key[1]!=old[1]+1:problems.append('sequence hole/nonmonotonic')
            if stamp<=old_stamp:problems.append('capture nonmonotonic')
            if stamp-old_stamp>.1:problems.append('capture gap>100ms')
        if problems:out['unknown'].append({'index':index,'reasons':problems})
        if row.get('state')!='Fresh':previous=None;continue
        rms=row.get('rms',[])
        if len(rms)!=2 or any(not isinstance(v,(int,float)) or not math.isfinite(v) or v<0 for v in rms):out['unknown'].append({'index':index,'reason':'invalid RMS'});previous=None;continue
        deficit=[WINDOW_MS*max(0,1-(rms[c]/EXPECTED_RMS[c])**2) for c in range(2)]
        observation['D_ms']=deficit
        if rms==[0.,0.] or not correct_bands(row):out['flags'].append({'index':index,'reason':'fullzero/wrongband'})
        if previous and key[0]==previous[0][0] and key[1]==previous[0][1]+1:
            sums=[previous[2][c]+deficit[c] for c in range(2)]
            out['max_adjacent_sum_D_ms']=[max(out['max_adjacent_sum_D_ms'][c],sums[c]) for c in range(2)]
            if max(sums)>5:out['flags'].append({'index':index,'reason':'adjacentD>5ms','sum_D_ms':sums})
        previous=(key,stamp,deficit)
    # Only a candidate: markers + full post-uncork FFT windows avoid claiming old tail as new PCM.
    uncorks=[e for e in events if e['event']=='first-uncork' and audit.get('injections')
             and e['monotonic']>audit['injections'][-1]['CONT_completed_monotonic']]
    if uncorks:
        uncork=uncorks[0]['monotonic'];zero=[];candidate=None
        for row in rows:
            try:
                stamp=capture_ms(row)/1000
                if row.get('state')=='Fresh' and row.get('rms')==[0.,0.] and audit['injections'][-1]['STOP_requested_monotonic']<=stamp<=uncork:zero.append(stamp)
                if candidate is None and stamp-WINDOW_MS/1000>=uncork and row.get('state')=='Fresh' and correct_tone(row):candidate=stamp
            except (ValueError,TypeError):pass
        out['post_recovery_candidate']={'new_uncork':uncorks[0],'fullzero_barrier_captures':zero,
            'first_full_window_correct_after_uncork':candidate,
            'correct_500ms_window':ready_window(rows,after=uncork+WINDOW_MS/1000),
            'limit':'candidate marker/FFT bracket, not independent exact PCM generation or audible-gap attribution'}
    out['zero_deficit_score']='FLAG' if out['flags'] else ('UNKNOWN' if out['unknown'] else 'NO_FLAG_IN_SCOPED_WITNESS_SPAN')
    out['overall_coverage']='UNKNOWN: unbounded end tail remains'
    out['acceptance']='MATCHED_RECOVERY_MEASUREMENTS_ONLY' if phase=='matched' else out['zero_deficit_score']
    return out


def main():
    p=argparse.ArgumentParser(description=__doc__);p.add_argument('--run-directory',type=Path,required=True)
    p.add_argument('--engine-log',type=Path,required=True);p.add_argument('--phase',choices=['matched','reserve'],default='matched')
    p.add_argument('--output',type=Path,required=True);a=p.parse_args()
    if a.output.exists():p.error('refuse overwriting any retained analysis')
    rows=[json.loads(line) for line in (a.run_directory/'monitor.jsonl').read_text().splitlines() if line.strip()]
    audit=json.loads((a.run_directory/'injection-audit.json').read_text())
    safe.save(a.output,report(audit,rows,a.engine_log.read_text(),a.phase))


if __name__=='__main__':main()
