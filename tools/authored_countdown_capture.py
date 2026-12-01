#!/usr/bin/env python3
"""Two finite ordinary CLI captures of the unchanged authored Countdown layer.

Run inside the central enforced process-tree runner. No desktop, install or
service action. Pillow is the existing operator-side PNG inspection dependency.
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess

from PIL import Image

EPOCHS = (1798156680000, 1798156740000)
EXPECTED = ('Time until Christmas:\n0 hours, 2 minutes',
            'Time until Christmas:\n0 hours, 1 minutes')
FONT_SHA256 = '6038a160b491e121c1f12c7bccb4a9c8730296e3adc1086a059404ed84b7451c'
REGION = (300, 450, 790, 590)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def snapshot(log):
    entries = [json.loads(line[len('text snapshot '):]) for line in log.splitlines()
               if line.startswith('text snapshot ')]
    require(len(entries) == 1, 'exactly one authored text snapshot required')
    return entries[0]


def pixels(first, second):
    with Image.open(first) as image:
        require(image.size == (1920, 1080), 'wrong capture dimensions')
        a = image.convert('RGBA').tobytes()
    with Image.open(second) as image:
        require(image.size == (1920, 1080), 'wrong second dimensions')
        b = image.convert('RGBA').tobytes()
    changed = 0
    ink = [0, 0]
    bounds = [1920, 1080, -1, -1]
    for offset in range(0, len(a), 4):
        x, y = (offset // 4) % 1920, (offset // 4) // 1920
        inside = REGION[0] <= x < REGION[2] and REGION[1] <= y < REGION[3]
        for index, data in enumerate((a, b)):
            pixel = data[offset:offset + 4]
            require(pixel[3] == 255, 'capture alpha is not opaque')
            # Authored .7 clear with .541/.537 source-over glyph color. No
            # opaque black rectangle or foreign preview content is admitted.
            require(all(136 <= channel <= 180 for channel in pixel[:3]),
                    'pixel outside authored clear/text color envelope')
            if min(pixel[:3]) < 177:
                require(inside, 'non-background pixels outside authored text region')
                ink[index] += 1
        if a[offset:offset + 4] != b[offset:offset + 4]:
            require(inside, 'time delta outside authored text region')
            changed += 1
            bounds = [min(bounds[0], x), min(bounds[1], y), max(bounds[2], x), max(bounds[3], y)]
    require(changed > 0 and min(ink) > 0, 'both text and its time delta must be visible')
    return dict(changed_pixels=changed, changed_bbox_inclusive=bounds,
                text_region=list(REGION), non_background_pixels=ink,
                outside_region_identical=True, transparent_source_over_envelope=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('engine', type=Path)
    parser.add_argument('worker', type=Path)
    parser.add_argument('private_project', type=Path)
    parser.add_argument('font', type=Path)
    parser.add_argument('evidence', type=Path)
    args = parser.parse_args()
    require(args.engine.is_absolute() and args.worker.is_absolute() and args.font.is_absolute(),
            'all executable/font authorities must be absolute')
    identity = json.loads((args.private_project / 'identity.json').read_text())
    require(identity['scope'] == 'minimal-authored-countdown-object38-only-DejaVu-replacement', 'wrong fixture scope')
    for key, expected in {
        'source_scene_sha256': '05b21137dffea2e0936dd964c52ee892c7355644df608d432d794cb216cab82b',
        'object_sha256': '26a6c50e6ad1004ccd270bf9007f1a35ffada25a06033cbc2fc5d1b9b7a0e6c2',
        'script_sha256': 'ac0463075411dc05476889c2aa2ec8f3d657f7f6dfd839ca4e4041e5f149dfb7',
        'derived_scene_sha256': '8503560fca2b2d835fefe67ee33bc33e9bebaf4425b5e41de8778966245cabc0',
        'object_bytes_preserved': True,
    }.items():
        require(identity.get(key) == expected, f'wrong original identity: {key}')
    require(sha(args.private_project / 'scene.json') == identity['derived_scene_sha256'], 'changed private scene')
    require(sha(args.font) == FONT_SHA256, 'wrong explicit DejaVu font')
    args.evidence.mkdir(mode=0o700)
    records = []
    for index, (epoch, expected) in enumerate(zip(EPOCHS, EXPECTED)):
        output = args.evidence / f'{index + 1}.png'
        argv = [str(args.engine), 'capture', str(args.private_project), '--capture-text',
                '--script-worker', str(args.worker), '--text-font-alias', f'systemfont_segoe={args.font}',
                '--time', '0', '--epoch-millis', str(epoch), '--size', '1920x1080', '--output', str(output)]
        result = subprocess.run(argv, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=12, check=False)
        require(len(result.stdout) <= 256 * 1024, 'capture log exceeds limit')
        log = result.stdout.decode('utf-8', errors='strict')
        (args.evidence / f'{index + 1}.log').write_text(log)
        require(result.returncode == 0 and output.is_file(), f'capture {index + 1} failed; see saved log')
        require('authored text snapshot child reaped before GPU preparation' in log, 'missing text child retirement receipt')
        require('text capture profile: effect-free transparent glyph source-over' in log and
                'explicit text font alias systemfont_segoe ->' in log, 'missing explicit font/composition policy')
        value = snapshot(log)
        require(value['object_index'] == 0 and value['value'] == expected and
                value['epoch_millis'] == epoch and value['timezone'] == 'UTC', 'wrong original script output')
        records.append(dict(argv=argv, snapshot=value, png_sha256=sha(output)))
    require(sha(args.font) == FONT_SHA256, 'font source changed during captures')
    require(sha(args.private_project / 'scene.json') == identity['derived_scene_sha256'], 'scene changed during captures')
    summary = dict(status='PASS_AUTHORED_COUNTDOWN_NORMAL_LOADER_CAPTURE_NOT_FULL_MINIMAL',
                   identity=identity, captures=records, font_sha256=FONT_SHA256,
                   actual_font='DejaVu Sans', segoe_metrics_parity=False,
                   pixels=pixels(args.evidence / '1.png', args.evidence / '2.png'),
                   engine_sha256=sha(args.engine), worker_sha256=sha(args.worker),
                   limits='one fixed-clock native text snapshot; no live text integration; no Clock/perspective/effect/full-package parity',
                   desktop='UNCHANGED')
    (args.evidence / 'summary.json').write_text(json.dumps(summary, indent=2) + '\n')
    print(json.dumps(summary))


if __name__ == '__main__':
    main()
