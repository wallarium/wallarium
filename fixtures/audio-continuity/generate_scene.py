#!/usr/bin/env python3
"""Generate a first-party continuous-tone scene; CPU only, fresh outputs only."""
import argparse
import hashlib
import importlib.util
import json
import math
from pathlib import Path
import struct
import sys
import wave

RATE=48000
FRAMES=96000


def digest(path):return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--output',type=Path,required=True)
    p.add_argument('--manifest',type=Path,required=True)
    args=p.parse_args()
    repository=Path(__file__).resolve().parents[2]
    output=args.output.resolve();manifest=args.manifest.resolve()
    if not output.is_relative_to(repository/'artifacts') or not manifest.is_relative_to(repository/'artifacts'):
        p.error('outputs must stay in ignored artifacts/')
    if output.exists() or manifest.exists():p.error('fixture and manifest must be NEW')
    # Reuse only the existing first-party TEX encoder, without invoking its CLI.
    sys.dont_write_bytecode=True
    source=repository/'fixtures/audio-daily-scene/generate.py'
    spec=importlib.util.spec_from_file_location('firstparty_scene_texture',source)
    module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
    output.mkdir(parents=True)
    def write(name,data):
        destination=output/name;destination.parent.mkdir(parents=True,exist_ok=True)
        with destination.open('xb')as f:f.write(data)
    def descriptor(name,value):write(name,(json.dumps(value,indent=2)+'\n').encode())
    descriptor('project.json',dict(type='scene',file='scene.json',title='First-party continuous scene audio'))
    descriptor('scene.json',dict(general=dict(orthogonalprojection=dict(width=64,height=32),clearcolor='0 0 0'),objects=[
        dict(id=1,image='models/panel.json',origin='32 16 0',size='64 32'),
        dict(id=2,sound=['sounds/tone.wav'],playbackmode='loop',volume=1.,startsilent=False)]))
    descriptor('models/panel.json',dict(material='materials/panel.json'))
    descriptor('materials/panel.json',dict(passes=[dict(shader='genericimage2',blending='normal',textures=['fixture/panel'])]))
    write('materials/fixture/panel.tex',module.texture(64,32,bytes([64,32,16,255])*(64*32)))
    shader_sources=[]
    for extension in ('vert','frag'):
        shader=repository/f'crates/wlr-content/tests/fixtures/genericimage2.{extension}'
        data=shader.read_bytes()
        if len(data)>65536:raise ValueError('repo shader size bound')
        write(f'shaders/genericimage2.{extension}',data);shader_sources.append(shader)
    # Integer period64 and16 sample codes; repeat their shared64-frame period.
    period=b''.join(struct.pack('<hh',round(.5*32767*math.sin(2*math.pi*750*n/RATE)),
                               round(.25*32767*math.sin(2*math.pi*3000*n/RATE)))for n in range(64))
    pcm=period*(FRAMES//64)
    if FRAMES%64:raise ValueError('nonintegral loop periods')
    destination=output/'sounds/tone.wav';destination.parent.mkdir()
    with wave.open(str(destination),'wb')as wav:
        wav.setparams((2,2,RATE,0,'NONE','not compressed'));wav.writeframes(pcm)
    with wave.open(str(destination),'rb')as wav:
        if (wav.getnchannels(),wav.getsampwidth(),wav.getframerate(),wav.getnframes())!=(2,2,RATE,FRAMES):
            raise ValueError('WAV framing mismatch')
        decoded=wav.readframes(FRAMES+1)
    if decoded!=pcm or decoded[:256]!=decoded[-256:]:raise ValueError('loop-period PCM mismatch')
    energy=[0.,0.]
    for frame,(left,right)in enumerate(struct.iter_unpack('<hh',decoded)):
        expected=struct.unpack_from('<hh',period,(frame%64)*4)
        if (left,right)!=expected:raise ValueError('nonperiodic samples')
        energy[0]+=(left/32768)**2;energy[1]+=(right/32768)**2
    rms=[math.sqrt(v/FRAMES)for v in energy]
    expected=[.5/math.sqrt(2),.25/math.sqrt(2)]
    if any(abs(a/b-1)>.02 for a,b in zip(rms,expected)):raise ValueError('RMS outside2percent')
    files=[dict(path=str(path.relative_to(repository)),bytes=path.stat().st_size,sha256=digest(path))
           for path in sorted(output.rglob('*'))if path.is_file()]
    record=dict(schema=1,fixture_contract=dict(type='scene',image_size=[64,32],image_rgba=[64,32,16,255],
        sound_objects=1,authored_gain=1.,loop=True,start_silent=False,master_cli_percent=100,
        wav=dict(rate=RATE,channels=2,encoding='PCM16LE',frames=FRAMES,duration_seconds=2,
                 frequencies_hz=[750,3000],peak_amplitudes=[.5,.25],expected_rms=expected,
                 measured_normalized_pcm16_rms=rms,rms_relative_tolerance=.02,shared_period_frames=64),
        validation='all96000frames equal periodic64frame code; first/last periods identical; WAV framing and RMS checked; wrap derivative is normal adjacent periodic sample step, no authored quiet'),
        files=files,source_files=[dict(path=str(path.relative_to(repository)),sha256=digest(path))
              for path in [Path(__file__).resolve(),source,*shader_sources]],
        proof_limit='CPU generation only; engine parse/render/native playback and controlled SIGSTOP continuity not executed')
    with manifest.open('x')as f:json.dump(record,f,indent=2);f.write('\n')
    print(json.dumps(dict(manifest_sha256=digest(manifest),files=len(files),frames=FRAMES,rms=rms)))


if __name__=='__main__':main()
