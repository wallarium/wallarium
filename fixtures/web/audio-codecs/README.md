These are first-party generated test tones, with no Steam or user assets.
Each file contains two seconds of48kHz stereo: left440Hz, right1760Hz,
peak amplitude0.25. MP3 uses libmp3lame192k independent stereo; Ogg contains
Vorbis encoded with libvorbis quality5; FLAC uses compression5. Ogg Vorbis
is a separate codec from Ogg Opus; this fixture makes no Opus claim.

Regenerate with `python3 fixtures/web/audio-codecs/generate.py` using installed
FFmpeg with libmp3lame/libvorbis/flac encoders. The source samples and encoding
options are fixed; container metadata/serial numbers and encoded bytes may
vary with FFmpeg/codec versions. No audio device is opened by generation.
The initial fixture generation used FFmpeg n9.0.2. All files are below4MiB.

Native tests in `crates/wlr-web/tests/cef_codecs.rs` use normal rooted assets,
`with_local_audio` and actual `poll_audio` PCM. Encoding availability or HTML
play events alone do not establish CEF codec support. Tests require explicit
CEF runtime selection and coordinated native execution. They consume PCM in
memory without a host playback sink.
