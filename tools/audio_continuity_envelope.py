#!/usr/bin/env python3
"""Bounded offline Winter sound energy bounds; no PCM or source asset is persisted."""
import argparse
import bisect
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import re
import selectors
import stat
import struct
import subprocess
import time

ASSET='sounds/Creative Self - A Forgotten Place (www.hotplayer.ru).mp3'
EXPECTED='a97f83c1dd08504a03e005e4695fd9a387e4f5728d8ac58d809b80a5a7784e37'
RATE=48000
CELL=480
WINDOW=2048


def bounded(path,limit):
    fd=os.open(path,os.O_RDONLY|os.O_CLOEXEC|os.O_NOFOLLOW|os.O_NONBLOCK)
    with os.fdopen(fd,'rb') as stream:
        s=os.fstat(stream.fileno())
        if not stat.S_ISREG(s.st_mode) or s.st_size>limit:raise ValueError('input outside regular-file budget')
        data=stream.read(limit+1)
    if len(data)>limit:raise ValueError('input grew beyond budget')
    return data


def extract(project):
    data=bounded(project/'scene.pkg',64<<20);position=0
    def integer():
        nonlocal position
        if position+4>len(data):raise ValueError('truncated package')
        n=struct.unpack_from('<I',data,position)[0];position+=4;return n
    def string():
        nonlocal position
        n=integer()
        if n>4096 or position+n>len(data):raise ValueError('invalid bounded package string')
        result=data[position:position+n].decode();position+=n;return result
    if string()!='PKGV0009':raise ValueError('unexpected Winter package version')
    count=integer()
    if count>16384:raise ValueError('package entry limit')
    entries={}
    for _ in range(count):
        name=string();offset=integer();size=integer()
        if name in entries or size>16<<20 or any(p in ('','.','..')for p in name.split('/')):raise ValueError('invalid package entry')
        entries[name]=(offset,size)
    base=position
    if any(base+o+n>len(data)for o,n in entries.values()):raise ValueError('package payload outside bounds')
    offset,size=entries[ASSET];asset=data[base+offset:base+offset+size]
    if hashlib.sha256(asset).hexdigest()!=EXPECTED:raise ValueError('MP3 source hash mismatch')
    return asset,dict(package_sha256=hashlib.sha256(data).hexdigest(),asset_relative=ASSET,
                      asset_sha256=EXPECTED,asset_bytes=size,payload_offset=base+offset)


def decode(asset):
    # Seekable anonymous memory matches AudioDecoder's owned regular seekable input;
    # unlike a pipe, it preserves MP3 demuxer seek/duration/gapless capabilities.
    if not hasattr(os,'memfd_create'):
        raise ValueError('Python build lacks memfd_create; use installed /usr/bin/python3')
    fd=os.memfd_create('wlr-offline-envelope',os.MFD_CLOEXEC|os.MFD_ALLOW_SEALING)
    try:
        with os.fdopen(os.dup(fd),'wb') as f:f.write(asset)
        os.lseek(fd,0,os.SEEK_SET)
        fcntl.fcntl(fd,fcntl.F_ADD_SEALS,fcntl.F_SEAL_WRITE|fcntl.F_SEAL_GROW|fcntl.F_SEAL_SHRINK|fcntl.F_SEAL_SEAL)
        command=['ffmpeg','-nostdin','-v','error','-threads','1','-protocol_whitelist','file,pipe',
            '-format_whitelist','mp3','-copyts','-i','/proc/self/fd/0','-map','0:a:0','-vn','-sn','-dn',
            '-af','aresample=48000,asetnsamples=n=480:p=0','-ac','2','-ar','48000','-c:a','pcm_f32le',
            '-f','tee','[f=f32le]pipe:1|[f=framecrc]pipe:2']
        child=subprocess.Popen(command,stdin=fd,stdout=subprocess.PIPE,stderr=subprocess.PIPE)
        output=[bytearray(),bytearray()];limits=[64<<20,4<<20];deadline=time.monotonic()+90
        try:
            with selectors.DefaultSelector() as selector:
                for i,stream in enumerate((child.stdout,child.stderr)):
                    os.set_blocking(stream.fileno(),False);selector.register(stream,selectors.EVENT_READ,i)
                while selector.get_map():
                    if time.monotonic()>deadline:raise ValueError('offline decode90s deadline')
                    for key,_ in selector.select(min(.25,max(0,deadline-time.monotonic()))):
                        chunk=os.read(key.fileobj.fileno(),65536)
                        if not chunk:selector.unregister(key.fileobj);continue
                        target=output[key.data]
                        if len(target)+len(chunk)>limits[key.data]:raise ValueError('decoder output budget exceeded')
                        target.extend(chunk)
            if child.wait(timeout=2)!=0:raise ValueError('FFmpeg decode failed')
        finally:
            if child.poll() is None:child.kill();child.wait(timeout=2)
            child.stdout.close();child.stderr.close()
    finally:os.close(fd)
    pcm,crc=output
    if len(pcm)%8:raise ValueError('partial stereo frame')
    packets=[]
    for line in crc.decode().splitlines():
        if line.startswith('#'):continue
        match=re.fullmatch(r'\s*0,\s*(-?\d+),\s*(-?\d+),\s*(\d+),\s*(\d+),\s*0x[0-9a-fA-F]+',line)
        if not match:raise ValueError('unexpected framecrc/error output')
        dts,pts,frames,size=map(int,match.groups())
        if frames>480 or size!=frames*8:raise ValueError('unexpected production block size')
        packets.append((pts,frames))
    if not packets or '#tb 0: 1/48000' not in crc.decode():raise ValueError('missing timestamp timebase')
    if sum(n for _,n in packets)*8!=len(pcm):raise ValueError('timestamp/PCM frame count mismatch')
    if any(b[0]!=a[0]+a[1]for a,b in zip(packets,packets[1:])):raise ValueError('noncontiguous source timestamps')
    return pcm,packets


def energy_cells(pcm):
    sums=[];energy=[0.,0.];count=0
    for left,right in struct.iter_unpack('<ff',pcm):
        for c,v in enumerate((left,right)):
            if not math.isfinite(v):raise ValueError('nonfinite decoded PCM')
            v=max(-1.,min(1.,v));energy[c]+=v*v
        count+=1
        if count%CELL==0:sums.append(energy);energy=[0.,0.]
    if count%CELL:sums.append(energy)
    return count,sums


def bounds(count,sums,lo,hi):
    """ALL integer sample starts in inclusive[lo,hi], periodic source, not grid samples."""
    edges=list(range(0,count,CELL))+[count]
    def integrate(start,end,whole):
        result=[0.,0.]
        while start<end:
            cycle=start//count;left=start-cycle*count;right=min(count,end-cycle*count)
            first=bisect.bisect_right(edges,left)-1
            last=min(len(sums)-1,bisect.bisect_left(edges,right)-1)
            for k in range(first,last+1):
                if not whole or (edges[k]>=left and edges[k+1]<=right):
                    for c in range(2):result[c]+=sums[k][c]
            start=cycle*count+right
        return result
    lower=integrate(hi,lo+WINDOW,True) if hi<lo+WINDOW else [0.,0.]
    upper=integrate(lo,hi+WINDOW,False)
    return [[math.sqrt(v/WINDOW)for v in lower],[math.sqrt(v/WINDOW)for v in upper]]


def controls():
    count=4800
    zeros=[[0.,0.]for _ in range(10)]
    assert bounds(count,zeros,0,479)==[[0.,0.],[0.,0.]]
    constant=[[480.,120.]for _ in range(10)]
    for lo,hi in [(0,479),(4320,4799),(4799,4799)]:
        lower,upper=bounds(count,constant,lo,hi)
        assert lower[0]<=1<=upper[0] and lower[1]<=.5<=upper[1]
        assert lower[0]*.1<=.1<=upper[0]*.1
    # Boundary-straddling quiet→nonzero must never invent a positive lower bound.
    step=[[0.,0.]for _ in range(5)]+[[480.,480.]for _ in range(5)]
    assert bounds(count,step,0,479)[0]==[0.,0.]
    assert bounds(count,step,1920,2399)[0][0]<1
    # Exhaust every start in each cell against independently explicit sample sums.
    samples=[0. if i<2400 else 1. for i in range(count)]
    for lo in range(0,count,CELL):
        lower,upper=bounds(count,step,lo,min(count-1,lo+479))
        energy=sum(samples[(lo+j)%count]for j in range(WINDOW))
        for start in range(lo,min(count,lo+480)):
            if start>lo:energy+=samples[(start+WINDOW-1)%count]-samples[(start-1)%count]
            actual=math.sqrt(energy/WINDOW)
            assert lower[0]<=actual+1e-12 and actual<=upper[0]+1e-12
    print('CPU zero/gain/phase-boundary/all4800 candidate starts PASS')


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--project',type=Path);parser.add_argument('--output',type=Path)
    parser.add_argument('--self-test',action='store_true');args=parser.parse_args()
    if args.self_test:controls();return
    if not args.project or not args.output:parser.error('--project and --output required')
    if args.output.exists():parser.error('output must be NEW')
    asset,source=extract(args.project);pcm,packets=decode(asset);count,sums=energy_cells(pcm)
    if count<WINDOW or count>RATE*180:raise ValueError('decoded duration outside fixture budget')
    del pcm
    data=[]
    for lo in range(0,count,CELL):
        hi=min(count-1,lo+CELL-1);lower,upper=bounds(count,sums,lo,hi)
        data.append([lo,hi,lower,upper])
    record=dict(schema=1,source=source,analyzer_sha256=hashlib.sha256(bounded(Path(__file__),1<<20)).hexdigest(),
        decoded=dict(rate=RATE,channels=2,frames=count,period_seconds=count/RATE,period_rational=[count,RATE],
                     first_pts_frames=packets[0][0],last_end_pts_frames=packets[-1][0]+packets[-1][1],
                     first_pts_ns=packets[0][0]*1000000000//RATE,
                     tail_semantics='contiguous48k framecrc; period=(last_end-first); matches production sound.rs tail delta from actual first block, not encoded MP3 duration'),
        conversion='production audio.rs copyts/aresample48000/asetnsamples480p0/stereo pcm_f32le, finite clamp[-1,1]',
        gain=dict(authored=.5,master=.2,combined=.1),window_frames=WINDOW,start_cell_frames=CELL,
        bounds='For every inclusive integer start cell: common intersection whole-energy cells lower-bound all windows; union touched-energy cells upper-bound all windows; periodic wrap. For uncertain candidate start interval take min lower/max upper over ALL intersecting cells. No grid-only sampling.',
        rounding='double energy accumulation; apply relative1e-9 outward margin when comparing bounds; no exact waveform/FFT assertion',
        preregistration=dict(expected_nonzero_lower_rms_after_gain=.005,observed_quiet_rms=.0005,
            unexpected_quiet_min_seconds=.200,
            rule='both channels expected lower>=.005 across ALL phase candidates and measuredFresh observed both<.0005 for>=.2s; phase/capture-clock bracket must be independently QA-approved; unknownphase/age/generation/recovery=>NOT_VERIFIED, not dropout'),
        limits=dict(package_bytes=64<<20,asset_bytes=16<<20,pcm_bytes=64<<20,metadata_bytes=4<<20,decode_timeout_seconds=90),
        cells=data)
    with args.output.open('x')as stream:json.dump(record,stream,separators=(',',':'),allow_nan=False);stream.write('\n')
    nonzero=sum(all(v*.1>=.005 for v in row[2])for row in data)
    print(json.dumps(dict(output_sha256=hashlib.sha256(bounded(args.output,8<<20)).hexdigest(),frames=count,
        period_seconds=count/RATE,first_pts_frames=packets[0][0],cells=len(data),confident_nonzero_cells=nonzero)))


if __name__=='__main__':main()
