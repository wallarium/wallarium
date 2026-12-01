#!/usr/bin/env python3
"""Compare verified stored B1 prefix facts/hashes; never reread old raw pixels."""
import argparse
import hashlib
import json
from pathlib import Path


def read_receipt(path):
    path = Path(path)
    if not path.is_file() or path.stat().st_size > 32 * 1024**2:
        raise ValueError('bounded receipt required')
    raw = path.read_bytes()
    report = json.loads(raw)
    if report.get('complete') is not True or report.get('denominator') != 43:
        raise ValueError('complete verified43-prefix receipt required')
    cases = report.get('results', [])
    ids = [case['case_id'] for case in cases]
    if len(cases) != 43 or len(set(ids)) != 43:
        raise ValueError('duplicate or missing prefix case')
    return {case['case_id']: case for case in cases}, hashlib.sha256(raw).hexdigest()


def compare(before, after):
    if len(before) != 43 or len(after) != 43 or before.keys() != after.keys():
        raise ValueError('prefix denominator changed')
    changes = []
    checked = 0
    for ident, old in before.items():
        new = after[ident]
        for case in (old, new):
            if case.get('decode') != 'ok' or case.get('integrity') != 'verified':
                raise ValueError('unverified prefix outcome')
            frames = case.get('prefix', {}).get('frames')
            artifacts = case.get('frame_artifacts')
            if not isinstance(frames, list) or len(frames) != 16 or not isinstance(artifacts, list) or len(artifacts) != 16:
                raise ValueError('exact16 verified prefix frames and artifacts required')
        if old['media_sha256'] != new['media_sha256']:
            raise ValueError('media source changed')
        old_frames, new_frames = old['prefix']['frames'], new['prefix']['frames']
        if len(old_frames) != len(new_frames):
            changes.append({'case_id': ident, 'field': 'frame_count'})
            continue
        for index, (a, b) in enumerate(zip(old_frames, new_frames)):
            for field in ('source_pts_ns', 'pts_ns', 'duration_ns', 'width', 'height', 'stride', 'bytes'):
                if a[field] != b[field]:
                    changes.append({'case_id': ident, 'frame': index, 'field': field})
            if old['frame_artifacts'][index]['sha256'] != new['frame_artifacts'][index]['sha256']:
                changes.append({'case_id': ident, 'frame': index, 'field': 'rgba_sha256'})
            checked += 1
        if old['prefix']['info']['color_assumptions'] != new['prefix']['info']['color_assumptions']:
            changes.append({'case_id': ident, 'field': 'color_assumptions'})
    if checked != 688:
        raise ValueError('exact688 prefix comparisons required')
    return {'cases': 43, 'frames_compared': checked, 'changed': changes, 'unchanged': not changes,
            'scope': 'stored_verified_prefix_facts_and_hashes_no_old_raw_pixel_rescan'}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--before', required=True)
    parser.add_argument('--after', required=True)
    parser.add_argument('--output', required=True)
    args = parser.parse_args()
    before, before_hash = read_receipt(args.before)
    after, after_hash = read_receipt(args.after)
    result = compare(before, after)
    result.update(before_receipt_sha256=before_hash, after_receipt_sha256=after_hash)
    with Path(args.output).open('x') as output:
        json.dump(result, output, indent=2)
        output.write('\n')
    return 0 if result['unchanged'] else 2


if __name__ == '__main__':
    raise SystemExit(main())
