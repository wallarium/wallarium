#!/usr/bin/env python3
"""Privately isolate exact authored Minimal Countdown object bytes, never assets."""
import argparse
import hashlib
import json
from pathlib import Path
import re

import minimal_text_fixture as source


def object_bytes(scene, index):
    """Keep exact whitespace, field order, values and unchanged program bytes."""
    text = scene.decode('utf-8')
    match = re.search(r'"objects"\s*:\s*\[', text)
    if match is None:
        raise ValueError('missing object array')
    decoder = json.JSONDecoder()
    position = match.end()
    for current in range(index + 1):
        while position < len(text) and text[position] in ' \t\r\n,':
            position += 1
        start = position
        value, position = decoder.raw_decode(text, position)
        if current == index:
            return text[start:position].encode(), value
    raise ValueError('missing object')


def derive(scene):
    source.qualify(scene)
    raw, obj = object_bytes(scene, 2)
    parsed = json.loads(scene)
    if obj != parsed['objects'][2] or obj['id'] != 38 or obj['name'] != 'Countdown':
        raise ValueError('Countdown selector mismatch')
    if obj['perspective'] is not False or obj.get('effects') or obj['font'] != 'systemfont_segoe':
        raise ValueError('unexpected Countdown rendering profile')
    if obj['copybackground'] is not True or obj['opaquebackground'] is not False or obj['colorBlendMode'] != 0:
        raise ValueError('unexpected Countdown composition profile')
    # Other top-level members remain semantically exact. The sole object is
    # inserted verbatim, rather than serializing or rewriting its fields.
    header = {key: value for key, value in parsed.items() if key != 'objects'}
    prefix = json.dumps(header, ensure_ascii=False).encode()[:-1]
    output = prefix + b',"objects":[' + raw + b']}\n'
    if json.loads(output)['objects'] != [obj]:
        raise ValueError('derived object identity mismatch')
    return output, dict(scope='minimal-authored-countdown-object38-only-DejaVu-replacement',
                        source_scene_sha256=source.SCENE_HASH,
                        source_selector='$.objects[2]', derived_selector='$.objects[0]',
                        object_sha256=hashlib.sha256(raw).hexdigest(),
                        script_sha256=source.PROGRAMS[1][3],
                        derived_scene_sha256=hashlib.sha256(output).hexdigest(),
                        object_bytes_preserved=True, removed_object_ids=[13, 23],
                        font_alias='systemfont_segoe', font_source='operator-selected absolute DejaVuSans.ttf',
                        actual_font='DejaVu Sans', segoe_metrics_parity=False)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('project', type=Path)
    parser.add_argument('private_output', type=Path)
    args = parser.parse_args()
    scene = source.scene_bytes(source.bounded(args.project / 'scene.pkg', source.MAX_PACKAGE))
    payload, metadata = derive(scene)
    args.private_output.mkdir(mode=0o700)
    for name, data in [('scene.json', payload), ('project.json', b'{"type":"scene","file":"scene.json"}\n')]:
        with (args.private_output / name).open('xb') as stream:
            stream.write(data)
        (args.private_output / name).chmod(0o600)
    with (args.private_output / 'identity.json').open('x', encoding='utf-8') as stream:
        json.dump(metadata, stream, indent=2)
        stream.write('\n')
    (args.private_output / 'identity.json').chmod(0o600)
    print(json.dumps(metadata))


if __name__ == '__main__':
    main()
