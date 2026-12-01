# Original audio/video temporal oracle

Generate into a **new** private scratch directory:

```sh
python3 fixtures/audio/generate.py /tmp/wlr-audio-oracle-unique-name
```

The generator refuses an existing output directory, uses fixed bounded lavfi inputs
and a10s subprocess deadline, emits only original project.json+clip.mkv, and neither
changes audio devices nor starts playback. FFmpeg9/FFV1/PCM are existing prerequisites.
Do not put generated media or user Steam assets into Git.

One exact1s loop:64×64 video at20fps, frames0..3 white atPTS0,.05,.10,.15;
frames4..19 black atPTS.20 through.95. SourcePTS starts0, lastframe end1s.
Audio48kHz stereo: first9600frames/200ms have left750Hz sine amplitude.25,
right3000Hz sine amplitude.125; remaining38400frames/800ms are actual PCM zeros.
No encoder delay/compression (FFV1+pcm_f32le). Tone RMS before stream gain:
L=.1767767,R=.08838835. White/tone transitions both occur at0 and200ms perloop.

`wlr_audio::band_edges` uses20Hz..20kHz/64 logarithmic bands: left peakband33,
right peakband46 (zero-based). Hann2048-sample capture windows smear a transition
by up to42.67ms plus native capture/server/host scheduling delay. Query latest
snapshot timestamps; do not equate polling time with raw sample time.

Independent proof must compare pixels read back from the actual wgpu output with
monitor PCM/FFT events captured from the explicit owned virtual sink. Shared
VideoAudioSession clock vs framePTS is a separate weaker check. Declare latency
allowance before measuring; count startup and repeated white/tone transitions,
silence on black, channel separation, missing/duplicate loops and teardown. Raw
monitor audio need not be written to disk. No default sink/source or user audio is
required. Video/audio snapshots alone do not prove compositor presentation.
