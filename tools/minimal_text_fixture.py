#!/usr/bin/env python3
"""Derive private diagnostic input from unchanged, hash-qualified Minimal scripts.

Does not modify the original project or activate any wallpaper. The private JSON
contains asset source and must never be added to Git or a public evidence bundle.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import struct

MAX_PACKAGE = 64 << 20
MAX_SCENE = 4 << 20
SCENE_HASH = '05b21137dffea2e0936dd964c52ee892c7355644df608d432d794cb216cab82b'
PROGRAMS = (
    (1, 23, '<Clock>', '6e584ad2780fe738072c3b84c2e8d03e9ca42cafdfdb0d47cec00d94edcdad6c'),
    (2, 38, 'Time until Christmas:', 'ac0463075411dc05476889c2aa2ec8f3d657f7f6dfd839ca4e4041e5f149dfb7'),
)


def bounded(path, limit):
    with path.open('rb') as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_size > limit:
            raise ValueError('input is not a bounded regular file')
        data = stream.read(limit + 1)
        if len(data) > limit:
            raise ValueError('input grew past its limit')
        return data


def scene_bytes(data):
    if len(data) > MAX_PACKAGE:
        raise ValueError('package size limit')
    position = 0

    def integer():
        nonlocal position
        if position + 4 > len(data):
            raise ValueError('truncated package integer')
        value = struct.unpack_from('<I', data, position)[0]
        position += 4
        return value

    def string():
        nonlocal position
        size = integer()
        if size > 1024 or position + size > len(data):
            raise ValueError('invalid package string length')
        value = data[position:position + size].decode('utf-8')
        position += size
        return value

    if string() != 'PKGV0006':
        raise ValueError('unexpected Minimal package version')
    count = integer()
    if count > 16384:
        raise ValueError('package entry count limit')
    entries = {}
    for _ in range(count):
        name, offset, size = string(), integer(), integer()
        if name in entries or '\\' in name or '\0' in name or any(p in ('', '.', '..') for p in name.split('/')):
            raise ValueError('invalid or duplicate package entry')
        entries[name] = offset, size
    base = position
    if any(base + offset + size > len(data) for offset, size in entries.values()):
        raise ValueError('package payload outside file')
    if 'scene.json' not in entries:
        raise ValueError('missing scene.json')
    offset, size = entries['scene.json']
    if size > MAX_SCENE:
        raise ValueError('scene JSON limit')
    return data[base + offset:base + offset + size]


def qualify(scene):
    if hashlib.sha256(scene).hexdigest() != SCENE_HASH:
        raise ValueError('original Minimal scene hash mismatch')
    objects = json.loads(scene)['objects']
    programs = []
    for index, object_id, initial, expected in PROGRAMS:
        obj = objects[index]
        source = obj['text']['script']
        if obj['id'] != object_id or obj['text']['value'] != initial or hashlib.sha256(source.encode()).hexdigest() != expected:
            raise ValueError('original program identity mismatch')
        programs.append(dict(selector=f'$.objects[{index}].text.script', object_id=object_id,
                             source=source, initial=initial, source_sha256=expected))
    return dict(scope='minimal-unchanged-programs-supported-text-fixture',
                source_scene_sha256=SCENE_HASH, programs=programs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('project', type=Path)
    parser.add_argument('private_output', type=Path)
    args = parser.parse_args()
    data = bounded(args.project / 'scene.pkg', MAX_PACKAGE)
    payload = qualify(scene_bytes(data))
    args.private_output.mkdir(mode=0o700)
    target = args.private_output / 'programs.json'
    with target.open('x', encoding='utf-8') as stream:
        json.dump(payload, stream, ensure_ascii=False)
        stream.write('\n')
    target.chmod(0o600)
    # Metadata only on stdout; never script source or a raw package dump.
    print(json.dumps(dict(scope=payload['scope'], source_scene_sha256=SCENE_HASH,
                          programs=[{k: p[k] for k in ('selector', 'object_id', 'source_sha256')} for p in payload['programs']])))


if __name__ == '__main__':
    main()
