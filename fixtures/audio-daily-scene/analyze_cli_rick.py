#!/usr/bin/env python3
"""Read-only preregistered quiet-tone-quiet-repeat production Rick CLI screenshot oracle."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import re
import struct
import subprocess

ALGORITHM = dict(id='rick-production-cli-repeat-v2', size=[1920,1080], rgb_tolerance=3,
    masked_min_changed=8, masked_count=16, control_count=8,
    orientation='unique identity/hflip/vflip/180 matching quiet24 baseline only',
    monitor='nearest captured Instant to tone audit midpoint, ties earlier; Fresh age<=150ms; no signal best-fit',
    stability='all unique Fresh windows from1s before tone request through completion must have stereoRMS>.60 and response>.15',
    quiet='all unique Fresh windows from1s before quiet requests through completion have RMS<.002',
    projection='64 to16 MAX4; stereo average bins0,1; smoothstep(.5,1); perpass8bit quantization',
    phases=['quiet','tone','quiet2','tone2'],
    capture='audit raw monotonic request/completion; actual1920x1080 PNG; request-time not scanout')
INDICES=[603330,605251,607172,609093,610997,611014,611031,612918,612935,612952,614839,614856,614873,616760,616777,616794,768379,770298,772217,772236,774136,774155,776055,776074]
INSTANT=re.compile(r'Instant \{ tv_sec: (\d+), tv_nsec: (\d+) \}')


def read(p,limit=64<<20):
    if not p.is_file() or p.stat().st_size>limit:
        raise ValueError('input not a bounded regular file')
    with p.open('rb') as f:data=f.read(limit+1)
    if len(data)>limit:raise ValueError('input grew beyond limit')
    return data


def sha(data):return hashlib.sha256(data).hexdigest()


def rois(path):
    data=read(path,4<<20)
    line=next(l for l in data.decode().splitlines() if 'Rick authored ROI chosen before' in l)
    rows=[]
    for m in re.finditer(r'Roi \{ index: (\d+), base: \[(\d+), (\d+), (\d+)\], masks: \[([\d.eE+-]+), ([\d.eE+-]+)\] \}',line):
        i,r,g,b,m0,m1=m.groups();rows.append(dict(index=int(i),base=[int(r),int(g),int(b)],masks=[float(m0),float(m1)]))
    if [r['index'] for r in rows]!=INDICES or any(not 0<=v<=1 for r in rows for v in r['masks']):
        raise ValueError('ROI identity/mask contract changed')
    if any(r['base']!=([30,9,46] if i<16 else [227,120,157]) for i,r in enumerate(rows)):
        raise ValueError('ROI baseline contract changed')
    return rows,sha(data)


def png(path):
    data=read(path,16<<20)
    if data[:8]!=b'\x89PNG\r\n\x1a\n' or data[12:16]!=b'IHDR' or struct.unpack('>II',data[16:24])!=(1920,1080):
        raise ValueError('actual native1920x1080 PNG required')
    result=subprocess.run(['ffmpeg','-nostdin','-v','error','-threads','1','-i',str(path),
        '-frames:v','1','-f','rawvideo','-pix_fmt','rgb24','-threads','1','pipe:1'],
        check=True,timeout=15,stdout=subprocess.PIPE,stderr=subprocess.PIPE)
    if len(result.stdout)!=1920*1080*3:raise ValueError('unexpected RGB readback size')
    return result.stdout,sha(data)


def response(row):
    out=[]
    for channel in ('left','right'):
        values=row[channel]
        if len(values)!=64 or any(not math.isfinite(v) or v<0 for v in values):
            raise ValueError('invalid spectrum')
        out.append([min(1.,max(values[i:i+4])) for i in range(0,64,4)])
    average=sum(c[0]+c[1] for c in out)/4
    t=max(0.,min(1.,(average-.5)*2))
    return t*t*(3-2*t)


def expected(roi,r):
    q=lambda x:math.floor(max(0.,min(1.,x))*255+.5)/255
    values=[]
    for b in roi['base']:
        base=b/255
        first=q(base+base*r*1.48*roi['masks'][0])
        values.append(round(q(first+(min(1.,first*2)-first)*r*roi['masks'][1])*255))
    return values


def sample(pixels,index,orientation):
    x,y=index%1920,index//1920
    if orientation in ('hflip','180'):x=1919-x
    if orientation in ('vflip','180'):y=1079-y
    i=(y*1920+x)*3
    return list(pixels[i:i+3])


def close(a,b):return all(abs(x-y)<=3 for x,y in zip(a,b))


def analyze(audit_path,monitor_path,roi,evidence):
    audit=json.loads(read(audit_path,1<<20));captures=audit['captures']
    phases=('quiet','tone','quiet2','tone2');images={};times={}
    for name in phases:
        c=captures[name];start=float(c['requested_monotonic']);end=float(c['completed_monotonic'])
        if not math.isfinite(start+end) or end<start or end-start>3:
            raise ValueError('invalid bounded capture audit bracket')
        times[name]=(start,end)
        path=Path(c['path'])
        if not path.is_absolute():path=audit_path.parent/path
        # Completion must be recorded only after this actual PNG exists and is complete.
        if not c.get('png_exists_at_completion',False):
            raise ValueError('capture completion lacks explicit PNG-exists audit')
        images[name],image_sha=png(path)
        evidence.setdefault('png_sha256',{})[name]=image_sha
    if any(times[a][1]>=times[b][0] for a,b in zip(phases,phases[1:])):
        raise ValueError('capture phases not ordered')
    candidates=[o for o in ('identity','hflip','vflip','180') if all(close(sample(images['quiet'],r['index'],o),r['base']) for r in roi)]
    if len(candidates)!=1:raise ValueError('quiet-only screenshot orientation ambiguous or baseline mismatch')
    orientation=candidates[0];evidence['orientation']=orientation
    rows=[];seen=set()
    for line in read(monitor_path).decode().splitlines():
        if len(line)>32768:raise ValueError('monitor line exceeds bound')
        row=json.loads(line)
        if row.get('event')!='spectrum':continue
        m=INSTANT.fullmatch(row.get('captured_at_monotonic') or '')
        if not m:continue
        t=int(m[1])+int(m[2])/1e9;key=(row['generation'],row['sequence'])
        if key in seen:continue
        seen.add(key);row['_time']=t;rows.append(row)
    selected={};generations=set()
    for phase in phases:
        start,end=times[phase]
        window=[r for r in rows if start-1<=r['_time']<=end]
        if len(window)<5 or window[0]['_time']>start-.85 or window[-1]['_time']<end-.15:
            raise ValueError('insufficient fixed phase stability observation')
        if max(b['_time']-a['_time'] for a,b in zip(window,window[1:]))>.15:
            raise ValueError('monitor phase coverage gap')
        for r in window:
            if r['state']!='Fresh' or not 0<=r['captured_age_ns']<=150000000:
                raise ValueError('phase monitor not Fresh within150ms')
            generations.add(r['generation'])
            rms=r['rms']
            if len(rms)!=2 or any(not math.isfinite(v) for v in rms):raise ValueError('invalid RMS')
            if phase in ('tone','tone2'):
                if not all(v>.60 for v in rms) or response(r)<=.15:raise ValueError('tone stability contract failed')
            elif any(v>=.002 for v in rms):raise ValueError('quiet stability contract failed')
        midpoint=(start+end)/2
        chosen=min(window,key=lambda r:(abs(r['_time']-midpoint),r['_time']))
        if abs(chosen['_time']-midpoint)>.15:raise ValueError('no temporally associated monitor window')
        selected[phase]=chosen
    if len(generations)!=1:raise ValueError('monitor generation changed')
    responses={phase:response(selected[phase]) for phase in ('tone','tone2')}
    changed={phase:0 for phase in responses};checks=[]
    for i,point in enumerate(roi):
        observations={phase:sample(images[phase],point['index'],orientation) for phase in phases}
        targets={phase:expected(point,r) for phase,r in responses.items()}
        passed=close(observations['quiet'],point['base']) and close(observations['quiet2'],point['base'])
        for phase,target in targets.items():
            passed=passed and close(observations[phase],target)
            if i>=16:passed=passed and close(observations[phase],point['base'])
            elif not close(observations[phase],point['base']):changed[phase]+=1
        checks.append(dict(**point,observed=observations,tone_expected=targets,passed=passed))
    evidence.update(responses=responses,masked_changed=changed,roi_checks=checks,
        monitor_selected={k:{f:v for f,v in row.items() if f not in ('left','right')} for k,row in selected.items()},
        monitor_generation=next(iter(generations)),capture_audit_sha256=sha(read(audit_path)),monitor_sha256=sha(read(monitor_path)))
    if any(n<8 for n in changed.values()) or not all(c['passed'] for c in checks):raise ValueError('fixed authored ROI RGB contract failed')


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--roi-log',type=Path,required=True);p.add_argument('--capture-audit',type=Path)
    p.add_argument('--monitor',type=Path);p.add_argument('--output',type=Path,required=True)
    p.add_argument('--preregister',action='store_true');args=p.parse_args()
    if args.output.exists():p.error('output must be NEW')
    roi,roi_sha=rois(args.roi_log)
    e=dict(status='PREREGISTERED' if args.preregister else 'NOT_VERIFIED',algorithm=ALGORITHM,
           roi_log_sha256=roi_sha,analyzer_sha256=sha(read(Path(__file__))),roi=roi)
    if not args.preregister:
        if not args.capture_audit or not args.monitor:p.error('analysis requires --capture-audit and --monitor')
        try:analyze(args.capture_audit,args.monitor,roi,e);e['status']='VERIFIED_CLI_SCREENSHOT_RESPONSE'
        except (ValueError,KeyError,TypeError,OSError,subprocess.SubprocessError) as error:e['reason']=str(error)
    with args.output.open('x') as f:json.dump(e,f,indent=2,allow_nan=False);f.write('\n')
    print(json.dumps(dict(status=e['status'],reason=e.get('reason'),sha256=sha(read(args.output)))))


if __name__=='__main__':main()
