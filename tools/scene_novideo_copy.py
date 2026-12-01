#!/usr/bin/python3
"""Local copy of a Workshop scene whose MP4-in-TEX textures are replaced by a static TEX.

usage: python3 -I tools/scene_novideo_copy.py SRC_PROJECT_DIR DEST_DIR [--list]
                                              [--static NAME.tex]

Unpacks SRC/scene.pkg into DEST (plus project.json and the preview file), then
overwrites every .tex whose payload carries an MP4 (an `ftyp` box) with a copy of
the static texture (default: the first entry ending in `/Day.tex`). Scripts and
scene.json are not touched. This makes the "3122339805 without video" copy used
to measure SceneScript worker memory. The original refuses at load with
`video texture (MP4 in TEX)`. DEST must not exist (no overwrite). --list only
prints the video textures and the static candidate.
"""
import shutil
import struct
import sys
from pathlib import Path


def read_pkg(path):
    data = path.read_bytes()

    def string(offset):
        length = struct.unpack_from('<I', data, offset)[0]
        return data[offset + 4:offset + 4 + length].decode('utf-8'), offset + 4 + length

    _version, offset = string(0)
    count = struct.unpack_from('<I', data, offset)[0]
    offset += 4
    entries = []
    for _ in range(count):
        name, offset = string(offset)
        start, size = struct.unpack_from('<II', data, offset)
        offset += 8
        entries.append((name, start, size))
    return {name: data[offset + start:offset + start + size] for name, start, size in entries}


def is_video_tex(name, payload):
    # MP4 in TEX: the container's `ftyp` box appears right after the TEX headers.
    return name.endswith('.tex') and b'ftyp' in payload[:4096]


def main(argv):
    args = [a for a in argv if not a.startswith('--')]
    listing = '--list' in argv
    static_name = None
    if '--static' in argv:
        static_name = argv[argv.index('--static') + 1]
        args.remove(static_name)
    if len(args) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    src, dest = Path(args[0]), Path(args[1])
    files = read_pkg(src / 'scene.pkg')
    videos = sorted(name for name, payload in files.items() if is_video_tex(name, payload))
    if static_name is None:
        static_name = next((n for n in sorted(files) if n.endswith('/Day.tex') and n not in videos), None)
    if static_name not in files or static_name in videos:
        print(f'no static texture {static_name!r} in the package', file=sys.stderr)
        return 1
    if listing:
        print('video textures:', *videos, sep='\n  ')
        print('static:', static_name)
        return 0
    if dest.exists():
        print(f'{dest} exists; refusing to overwrite', file=sys.stderr)
        return 1
    for name, payload in files.items():
        target = dest / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(files[static_name] if name in videos else payload)
    for extra in src.iterdir():
        if extra.name != 'scene.pkg' and extra.is_file():
            shutil.copy2(extra, dest / extra.name)
    print(f'{dest}: {len(files)} files, {len(videos)} video textures -> {static_name}')
    return 0


if __name__ == '__main__':
    raise SystemExit(main(sys.argv[1:]))
