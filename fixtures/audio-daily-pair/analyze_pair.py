#!/usr/bin/env python3
"""Read-only, preregistered visual-baseline/audio attribution for the existing pair case."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import re
import struct
import subprocess

ALGORITHM = {
    'id': 'pair-framecoded-upload-baseline-v5',
    'rgb_tolerance_lsb': 2, 'peak_band_tolerance': 1, 'gain': .20,
    'rms_abs_tolerance': [.003, .002], 'fresh_age_max_s': .150,
    'unique_windows_per_code': 5, 'span_per_code_s': .200, 'minimum_codes': 2,
    'audio_transition_margin_s': .150, 'fft_window_s': 2048 / 48000,
    'baseline_phase_upper_exclusive_s': 23, 'source_end_exclusive_s': 53,
    'expected_phase_source': 'decoded both-B.png source-frame interval plus monotonic elapsed; never audio best-fit',
    'trace_use': 'PTS corroborates decoded pixel identity/latest-due selection only; upload Instant anchors phase with measured source-update gap and work; not scanout',
    'route_contract': 'video.rs returned_frame_origin/future_pts: Silent nonzero origin + future; Audio ZERO/None allowed only after native ready fence; at most one Silent-to-Audio transition; source PTS/count monotonic',
    'phase_domain': 'intersect derived baseline interval with first-cycle physical [0,53); empty intersection fails; preserve original upper bound/no-wrap checks',
    'startup_steady': 'fault=A original presignal; owner_first=B first unique positive; settled=matching >=0.5s positive_owner_window completed within fault+5s, never PCM-selected; entire FFT after settled; startup audit separate, first correct <=5s, old-A tail <=1s; reset0 anchored owner_first',
    'ambiguity': 'NOT_VERIFIED; no nearest matching audio code or widened tolerances',
}
INSTANT = r'Instant \{ tv_sec: (\d+), tv_nsec: (\d+) \}'
UPLOAD = re.compile(r'upload_serial=(\d+) upload_instant_source_pts_ns_duration=Some\(\(' + INSTANT + r', (-?\d+), ([^)]+)\)\)')
REQUEST = re.compile(r'presentation_request_not_scanout=Some\(' + INSTANT + r'\)')


def read(path, maximum=64 << 20):
    if not path.is_file() or path.stat().st_size > maximum:
        raise ValueError(f'not a bounded regular input: {path.name}')
    with path.open('rb') as stream:
        data = stream.read(maximum + 1)
    if len(data) > maximum:
        raise ValueError('input grew beyond limit')
    return data


def sha(data):
    return hashlib.sha256(data).hexdigest()


def instant(text):
    match = re.fullmatch(INSTANT, text)
    if not match:
        raise ValueError('missing raw monotonic Instant')
    return int(match[1]) + int(match[2]) / 1e9


def finite(value):
    value = float(value)
    if not math.isfinite(value):
        raise ValueError('nonfinite timing or observation')
    return value


def pixel(path):
    data = read(path)
    if data[:8] != b'\x89PNG\r\n\x1a\n' or data[12:16] != b'IHDR':
        raise ValueError('invalid PNG header')
    width, height = struct.unpack('>II', data[16:24])
    if not 1 <= width <= 4096 or not 1 <= height <= 4096:
        raise ValueError('PNG dimensions exceed bound')
    reply = subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-threads', '1', '-i', str(path),
                            '-vf', f'crop=1:1:{width // 2}:{height // 2}', '-frames:v', '1',
                            '-f', 'rawvideo', '-pix_fmt', 'rgb24', '-threads', '1', 'pipe:1'],
                           check=True, timeout=15, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if len(reply.stdout) != 3:
        raise ValueError('PNG center readback is not exactly one RGB pixel')
    return list(reply.stdout), sha(data)


def traces(path):
    uploads, requests = {}, set()
    lines=read(path).decode().splitlines()
    ready=[]
    for line in lines:
        if 'audio-group-fence phase=ready ' in line:
            match=re.search(r'at=(' + INSTANT + r')',line)
            if match:
                ready.append(instant(match[1]))
    for line in lines:
        match = UPLOAD.search(line)
        if match:
            serial, seconds, nanos, pts, duration = match.groups()
            fixed = dict(serial=int(serial), time=int(seconds) + int(nanos) / 1e9,
                         source_pts_ns=int(pts), duration_debug=duration)
            existing = uploads.setdefault(int(serial), dict(**fixed, observations=[]))
            if any(existing[k] != v for k,v in fixed.items()):
                raise ValueError('inconsistent upload identity')
            fields = dict(re.findall(r'(future_pts_ms|selected_origin_ms|video_update_count|video_update_max_gap_us|video_update_max_work_us|work_us)=(-?\d+)', line))
            existing['observations'].append({k:int(v) for k,v in fields.items()})
        match = REQUEST.search(line)
        if match:
            requests.add(int(match[1]) + int(match[2]) / 1e9)
    for upload in uploads.values():
        upload['audio_ready_before_upload']=any(t<=upload['time'] for t in ready)
    return sorted(uploads.values(), key=lambda r:r['time']), sorted(requests)


def initial_log(report, events, client):
    launches=[e for e in events if e['event']=='launch' and e.get('client')==client]
    if not launches:
        raise ValueError('missing initial client launch')
    launch=min(launches,key=lambda e:finite(e['elapsed']))
    logs=sorted(report.glob(f'{client}-engine-*.log'),key=lambda p:int(p.stem.rsplit('-',1)[1]))
    if not logs:
        raise ValueError('missing initial engine log')
    path=logs[0]
    pids={int(p) for p in re.findall(r'audio-group-fence [^\n]*?pid=(\d+)',read(path).decode())}
    if pids!={int(launch['engine']['pid'])}:
        raise ValueError('initial numeric engine log does not match launch PID group fence')
    return path


def update_uncertainty(uploads, candidate):
    observations=[o for u in uploads for o in u['observations']]
    required=('video_update_count','video_update_max_gap_us','video_update_max_work_us')
    if not observations or any(any(k not in o for k in required) for o in observations):
        raise ValueError('source update gap/work unmeasured')
    origins=[]
    for u in uploads:
        own={o.get('selected_origin_ms') for o in u['observations']}
        if len(own)!=1 or None in own:
            raise ValueError('ambiguous origin for one successful upload')
        origin=own.pop()
        if origin<0:
            raise ValueError('negative route origin')
        if origin==0:
            if not u['audio_ready_before_upload']:
                raise ValueError('ZERO Audio origin without prior native-ready fence')
            if any(o.get('future_pts_ms')!=-1 for o in u['observations']):
                raise ValueError('Audio route has inconsistent future-PTS representation')
        origins.append(origin)
    compressed=[v for n,v in enumerate(origins) if n==0 or origins[n-1]!=v]
    if len(compressed)>2 or (len(compressed)==2 and not(compressed[0]>0 and compressed[1]==0)):
        raise ValueError('route epoch reset/invalid origin transition')
    if any(b['source_pts_ns']<a['source_pts_ns'] for a,b in zip(uploads,uploads[1:])):
        raise ValueError('source PTS reset')
    next_ms=candidate['source_pts_ns']/1e6+50
    candidate_origin=candidate['observations'][0]['selected_origin_ms']
    if candidate_origin!=0 and not any(next_ms<=o.get('future_pts_ms',-1)<=next_ms+50 for o in candidate['observations']):
        raise ValueError('silent next future frame does not corroborate latest-due selection')
    counts=[o['video_update_count'] for o in observations]
    if max(counts)<2 or any(b<a for a,b in zip(counts,counts[1:])):
        raise ValueError('update-count epoch reset')
    gap=max(o['video_update_max_gap_us'] for o in observations)/1e6
    work=max(o['video_update_max_work_us'] for o in observations)/1e6
    upload_work=max(o.get('work_us',0) for o in candidate['observations'])/1e6
    return gap,work,upload_work


def event_time(event, epoch):
    return finite(event.get('monotonic', epoch + finite(event['elapsed'])))


def evaluate(report, monitor, book, evidence):
    result = json.loads(read(report / 'result.json', 4 << 20))
    events = result['events']
    epochs = [finite(e['monotonic']) - finite(e['elapsed']) for e in events if 'monotonic' in e and 'elapsed' in e]
    if not epochs or max(epochs) - min(epochs) > .002:
        raise ValueError('unmeasured/ambiguous pair monotonic epoch')
    epoch = min(epochs)
    shots = [e for e in events if e['event'] == 'private_screenshot_action_requested'
             and e.get('audit', {}).get('stage') == 'both' and e['audit'].get('client') == 'B']
    if len(shots) != 1:
        raise ValueError('need exactly one pre-takeover both-B screenshot audit')
    shot = shots[0]
    start = event_time(shot, epoch)
    end = epoch + finite(shot['audit']['reply_observed_elapsed'])
    if end < start or shot['audit'].get('returncode') != 0:
        raise ValueError('missing successful screenshot audit bracket')
    losses = [event_time(e, epoch) for e in events if e['event'] == 'external_stop_requested'
              and e.get('client') == 'A' and e.get('kind') == 'niri']
    kills = [event_time(e, epoch) for e in events if e['event'] == 'owning_engine_SIGKILL_requested'
             and e.get('client') == 'B']
    if len(losses) != 1 or len(kills) != 1 or not end < losses[0] < kills[0]:
        raise ValueError('baseline must precede unique A compositor loss and B engine kill')
    owners = [event_time(e, epoch) for e in events if e['event'] == 'first_unique_positive_observed'
              and e.get('client') == 'B' and losses[0] <= event_time(e, epoch) < kills[0]]
    if not owners:
        raise ValueError('no observed B ownership in fault interval')
    begin, stop = min(owners), kills[0]
    fault=losses[0]
    settled_events=[e for e in events if e['event']=='positive_owner_window' and e.get('client')=='B'
                    and e.get('first_unique_positive_monotonic')==begin
                    and e.get('bound_anchor_monotonic')==fault and finite(e.get('window_seconds',0))>=.5]
    if len(settled_events)!=1:
        raise ValueError('no unique matching predeclared B settled owner window')
    settled=event_time(settled_events[0],epoch)
    if settled<begin+.5 or settled>fault+5 or settled>=stop:
        raise ValueError('fixed B settled event outside ownership/deadline bounds')
    rgb, png_hash = pixel(report / 'both-B.png')
    frames = [f for f in book['frame_codes'] if all(abs(a - b) <= 2 for a, b in zip(rgb, f['rgb']))]
    if len(frames) != 1:
        raise ValueError('PNG frame color is ambiguous/outside fixed tolerance')
    frame = frames[0]
    blog=initial_log(report,events,'B')
    uploads, requests = traces(blog)
    # A source frame can be visible until the following successful upload. Color
    # selects identity; the screenshot audit supplies the complete time bracket.
    candidates = [u for n, u in enumerate(uploads) if u['time'] <= end
                  and (n + 1 == len(uploads) or uploads[n + 1]['time'] >= start)
                  and frame['start_s'] <= u['source_pts_ns'] / 1e9 < frame['end_s']]
    if len(candidates) != 1:
        raise ValueError('no unambiguous matching successful upload for PNG')
    upload = candidates[0]
    if not any(upload['time'] <= t <= end for t in requests):
        raise ValueError('matching upload lacks presentation request before screenshot reply')
    gap,work,upload_work=update_uncertainty(uploads,upload)
    # Pixel identifies the source interval; successful upload Instant supplies
    # its observed epoch. Cumulative SOURCE update gap/work bound latest-due lag.
    # Screenshot request/end bind image identity, not the phase reference clock.
    uncertainty=gap+work+upload_work
    reference=upload['time']
    lower,upper=frame['start_s']-uncertainty,frame['end_s']+uncertainty
    derived_lower,derived_upper=lower,upper
    lower,upper=max(0.,lower),min(53.,upper)
    if lower>=upper or derived_upper>=23 or derived_upper+stop-reference>=53:
        raise ValueError('baseline/no-wrap phase bounds not established')
    evidence['baseline']=dict(rgb=rgb,png_sha256=png_hash,frame=frame,
        screenshot_start=start,screenshot_end=end,reference_monotonic=reference,
        phase_interval=[lower,upper],derived_phase_interval=[derived_lower,derived_upper],measured_source_update_maxgap_s=gap,
        measured_source_update_maxwork_s=work,upload_work_s=upload_work,
        image_age_at_screenshot_bracket=[start-reference,end-reference],matching_upload=upload,
        timing_limit='upload/request-time evidence; not scanout; no dense 200ms PNG claim')
    # old-A is independently bounded from its own PNG and request/upload traces.
    argb, ahash = pixel(report / 'both-A.png')
    aframes = [f for f in book['frame_codes'] if all(abs(a-b) <= 2 for a,b in zip(argb,f['rgb']))]
    ashots = [e for e in events if e['event']=='private_screenshot_action_requested'
              and e.get('audit',{}).get('stage')=='both' and e['audit'].get('client')=='A']
    if len(aframes)!=1 or len(ashots)!=1:
        raise ValueError('old-A counterexample lacks independent visual baseline')
    aend=epoch+finite(ashots[0]['audit']['reply_observed_elapsed'])
    astart=event_time(ashots[0],epoch)
    if ashots[0]['audit'].get('returncode')!=0 or not astart<=aend<losses[0]:
        raise ValueError('old-A baseline audit invalid')
    alog=initial_log(report,events,'A')
    aus,ars=traces(alog)
    acandidates=[u for n,u in enumerate(aus) if u['time']<=aend
                 and (n+1==len(aus) or aus[n+1]['time']>=astart)
                 and aframes[0]['start_s']<=u['source_pts_ns']/1e9<aframes[0]['end_s']]
    if len(acandidates)!=1:
        raise ValueError('old-A upload identity ambiguous')
    agap,awork,auploadwork=update_uncertainty(aus,acandidates[0])
    au=agap+awork+auploadwork
    areference=acandidates[0]['time']
    evidence['old_A_baseline']=dict(frame=aframes[0],png_sha256=ahash,reference_monotonic=areference,uncertainty_s=au)
    selected, startup, groups, generations, seen = [], [], {}, set(), set()
    failures, coverage, first_correct = [], [], None
    expected=[v*.20 for v in book['expected_rms']]
    for line in read(monitor).decode().splitlines():
        if len(line)>32768:
            raise ValueError('monitor row exceeds bound')
        row=json.loads(line)
        if row.get('event')!='spectrum':
            continue
        if row.get('captured_at_monotonic') is None:
            if coverage and coverage[-1]<stop:
                failures.append('unmeasured capture during observed interval')
            continue
        t=instant(row['captured_at_monotonic'])
        if not fault-.150<=t<stop:
            continue
        identity=(row['generation'],row['sequence'])
        if identity in seen:
            continue
        seen.add(identity)
        age=finite(row['captured_age_ns'])/1e9
        fresh=row.get('state')=='Fresh' and 0<=age<=.150
        if not fresh:
            if t>=fault:
                failures.append('non-Fresh/over-age window in fault interval')
            continue
        coverage.append(t)
        if t<fault:
            continue
        generations.add(row['generation'])
        lo,hi=lower+t-reference-ALGORITHM['fft_window_s'],upper+t-reference
        codes=[c for c in book['intervals'] if c['eligible_start_s']<=lo and hi<=c['eligible_end_s']]
        code=codes[0] if len(codes)==1 else None
        bands=[]
        for channel in ('left','right'):
            values=[finite(v) for v in row[channel]]
            if len(values)!=64:
                raise ValueError('invalid monitor band count')
            bands.append(max(range(64),key=values.__getitem__))
        rms=[finite(v) for v in row['rms']]
        if len(rms)!=2:
            raise ValueError('invalid RMS channels')
        audible=any(rms[j]>ALGORITHM['rms_abs_tolerance'][j] for j in range(2))
        def matches(c):
            return all(abs(bands[j]-c[key])<=1 for j,key in enumerate(('left_peak_band','right_peak_band')))
        ok=bool(code and matches(code) and all(abs(rms[j]-expected[j])<=ALGORITHM['rms_abs_tolerance'][j] for j in range(2)))
        reset=[c for c in book['intervals'] if c['start_s']<=t-begin<c['end_s']]
        ap=aframes[0]['start_s']+t-areference
        old=[c for c in book['intervals'] if c['end_s']>=ap-au and c['start_s']<=ap+.05+au]
        old.append(book['intervals'][aframes[0]['audio_index']])
        old_matches=audible and any(matches(c) for c in old)
        alternatives_rejected=bool(reset and old) and not any(matches(c) for c in reset+old)
        steady=t-ALGORITHM['fft_window_s']>=settled
        observation=dict(captured_monotonic=t,identity=identity,age_s=age,
            predicted_interval=[lo,hi],expected_index=code['index'] if code else None,
            observed_bands=bands,rms=rms,audible=audible,signal_matches=ok,
            reset_indices=[c['index'] for c in reset],old_A_indices=sorted({c['index'] for c in old}),
            old_A_signature=old_matches,alternatives_rejected=alternatives_rejected)
        if ok and first_correct is None:
            first_correct=t
        if not steady:
            startup.append(observation)
            if audible and code and not ok and not(old_matches and t<=fault+1):
                failures.append('wrong audible startup window')
        elif code:
            selected.append(observation)
            if not ok:
                failures.append('eligible steady window violates fixed audio contract')
            if ok and alternatives_rejected:
                groups.setdefault(code['index'],[]).append(t)
        if old_matches and t-ALGORITHM['fft_window_s']>=fault+1:
            failures.append('old-A signature after one-second tail deadline (or unresolved A/B ambiguity)')
    qualified={str(i):dict(unique_windows=len(ts),span_s=max(ts)-min(ts)) for i,ts in groups.items()
               if len(ts)>=5 and max(ts)-min(ts)>=.200}
    coverage=sorted(coverage)
    gaps=[b-a for a,b in zip(coverage,coverage[1:])]
    measured_tail=bool(coverage and coverage[0]<=fault and coverage[-1]>=stop-.150 and (not gaps or max(gaps)<=.150))
    if not measured_tail:
        failures.append('unmeasured fault/tail interval: Fresh coverage gap exceeds existing150ms age bound')
    if first_correct is None or first_correct>fault+5:
        failures.append('first independently correct positive Fresh not observed within5s of fault')
    if len(generations)!=1 or len(qualified)<2:
        failures.append('need one monitor generation and two predicted steady codes each>=5 unique windows spanning>=200ms rejecting alternatives')
    evidence.update(fault_at=fault,owner_first=begin,settled_at=settled,ownership_interval=[begin,stop],
        steady_fft_start_at=settled,first_correct_positive=first_correct,
        first_correct_seconds_from_fault=first_correct-fault if first_correct else None,
        startup_audit=startup,startup_phase_verified=False,eligible_steady_windows=selected,
        qualified_codes=qualified,monitor_generations=sorted(generations),
        fault_tail_fresh_coverage=dict(measured=measured_tail,max_gap_s=max(gaps) if gaps else None),
        violations=sorted(set(failures)))
    if failures:
        raise ValueError('; '.join(sorted(set(failures))))


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--report',type=Path,required=True)
    parser.add_argument('--monitor',type=Path,required=True)
    parser.add_argument('--codebook',type=Path,required=True)
    parser.add_argument('--output',type=Path,required=True)
    parser.add_argument('--preregister',action='store_true',help='write algorithm/hash only; no report/monitor needed yet')
    args=parser.parse_args()
    if args.output.exists():
        parser.error('output must be NEW')
    data=read(args.codebook,1<<20)
    book=json.loads(data)
    evidence=dict(status='PREREGISTERED' if args.preregister else 'NOT_VERIFIED',algorithm=ALGORITHM,
                  codebook_sha256=sha(data),analyzer_sha256=sha(read(Path(__file__),1<<20)))
    if not args.preregister:
        try:
            if book['schema']!=2 or len(book['frame_codes'])!=1060 or len(book['intervals'])!=53:
                raise ValueError('unexpected codebook schema/cardinality')
            pairs=[(c['left_peak_band'],c['right_peak_band']) for c in book['intervals']]
            if any(abs(a[0]-b[0])<=2 and abs(a[1]-b[1])<=2
                   for n,a in enumerate(pairs) for b in pairs[n+1:]):
                raise ValueError('codebook is ambiguous under fixed plus/minus-one band tolerance')
            evidence['input_sha256']={
                'result.json':sha(read(args.report/'result.json',4<<20)),
                'monitor':sha(read(args.monitor)),
            }
            evaluate(args.report,args.monitor,book,evidence)
            evidence['status']='VERIFIED_REQUEST_TIME_ATTRIBUTION'
        except (ValueError,KeyError,TypeError,OSError,subprocess.SubprocessError,json.JSONDecodeError) as error:
            evidence['reason']=str(error)
    with args.output.open('x') as stream:
        json.dump(evidence,stream,indent=2,allow_nan=False)
        stream.write('\n')
    print(json.dumps({'status':evidence['status'],'reason':evidence.get('reason'),'output_sha256':sha(read(args.output))}))


if __name__=='__main__':
    main()
