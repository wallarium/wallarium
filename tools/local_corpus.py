#!/usr/bin/env python3
"""Private, bounded static Workshop inventory. Never starts a wallpaper backend."""
import argparse
from collections import Counter
import hashlib
import json
import math
import os
from pathlib import Path, PurePosixPath
import re
import signal
import stat
import time
from datetime import datetime, timezone
import uuid

ROOT = Path(__file__).resolve().parents[1]
CANCELLED = False


def source_paths():
    names = ['tools/local_corpus.py', 'tools/tests/test_local_corpus.py',
             'Cargo.lock', 'Cargo.toml', 'rust-toolchain.toml']
    names += [str(p.relative_to(ROOT)) for p in (ROOT / 'crates').rglob('*')
              if p.is_file() and (p.suffix in ('.rs', '.wgsl') or p.name == 'Cargo.toml')]
    return sorted(names)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=True).encode()


def source_snapshot():
    files = {name: sha((ROOT / name).read_bytes()) for name in source_paths()}
    return {'files': files, 'sha256': sha(canonical(files))}


class InventoryError(Exception):
    pass


def signature(info):
    return (info.st_dev, info.st_ino, info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def secure_open(path):
    """Reject symlinks in every component of an absolute input path."""
    path = Path(path).absolute()
    directory = os.open('/', os.O_RDONLY | os.O_DIRECTORY)
    try:
        for part in path.parts[1:-1]:
            child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=directory)
            os.close(directory)
            directory = child
        return os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
    finally:
        os.close(directory)



def secure_directory(path):
    fd = secure_open(path)
    if not stat.S_ISDIR(os.fstat(fd).st_mode):
        os.close(fd)
        raise InventoryError('not_directory')
    return fd


def anchored_stat(path):
    """Read only a child's own metadata through a no-follow parent handle."""
    path = Path(path)
    parent = secure_directory(path.parent)
    try:
        return os.stat(path.name, dir_fd=parent, follow_symlinks=False)
    finally:
        os.close(parent)

def bounded_read(path, limit):
    """O_NOFOLLOW and O_NONBLOCK avoid following links or waiting on FIFO input."""
    fd = secure_open(path)
    with os.fdopen(fd, 'rb') as stream:
        before = os.fstat(stream.fileno())
        if not stat.S_ISREG(before.st_mode):
            raise InventoryError('not_regular')
        if before.st_size > limit:
            raise InventoryError('metadata_byte_limit')
        data = stream.read(limit + 1)
        if len(data) > limit:
            raise InventoryError('metadata_byte_limit')
        if signature(before) != signature(os.fstat(stream.fileno())):
            raise InventoryError('changed_during_read')
        return data


def vdf(data, depth_limit=128):
    # Small strict KeyValues reader, not a parser for project or scene semantics.
    text = data.decode('utf-8-sig')
    pattern = re.compile(r'\s+|//[^\n]*|"(?:\\.|[^"\\])*"|[{}]|[^\s{}"]+')
    tokens = []
    offset = 0
    while offset < len(text):
        match = pattern.match(text, offset)
        if match is None:
            raise InventoryError('invalid_vdf_token_or_unterminated_string')
        token = match.group()
        offset = match.end()
        if not token.isspace() and not token.startswith('//'):
            tokens.append(token)
    pos = 0

    def value(token):
        if token.startswith('"'):
            return re.sub(r'\\([\\"])', r'\1', token[1:-1])
        return token

    def block(depth, nested):
        nonlocal pos
        if depth > depth_limit:
            raise InventoryError('vdf_depth_limit')
        result = {}
        while pos < len(tokens):
            key = tokens[pos]
            pos += 1
            if key == '}':
                if not nested:
                    raise InventoryError('unexpected_vdf_close')
                return result
            if key == '{' or pos >= len(tokens):
                raise InventoryError('invalid_vdf_pair')
            item = tokens[pos]
            pos += 1
            if item == '}':
                raise InventoryError('missing_vdf_value')
            key = value(key)
            if key in result:
                raise InventoryError('duplicate_vdf_key')
            result[key] = block(depth + 1, True) if item == '{' else value(item)
        if nested:
            raise InventoryError('unclosed_vdf_block')
        return result
    return block(0, False)


def json_depth(data, limit):
    level = 0
    string = escape = False
    for byte in data:
        if string:
            if escape:
                escape = False
            elif byte == 92:
                escape = True
            elif byte == 34:
                string = False
        elif byte == 34:
            string = True
        elif byte in (91, 123):
            level += 1
            if level > limit:
                raise InventoryError('json_depth_limit')
        elif byte in (93, 125):
            level -= 1


def safe_entry(name):
    return (isinstance(name, str) and bool(name) and '\\' not in name
            and not PurePosixPath(name).is_absolute()
            and not any(p in ('..', '') for p in name.split('/'))
            and ':' not in name and '\x00' not in name)


class Scanner:
    def __init__(self, limits):
        self.limits = limits
        self.deadline = time.monotonic() + limits['timeout']
        self.bytes = 0
        self.cancelled = False

    def check(self):
        if self.cancelled or CANCELLED:
            self.cancelled = True
            raise InventoryError('cancelled')
        if time.monotonic() >= self.deadline:
            raise InventoryError('time_limit')

    def tree(self, root):
        files, errors, observed = [], [], []
        pending = [(root, 0)]
        try:
            while pending:
                self.check()
                folder, depth = pending.pop()
                if depth > self.limits['depth']:
                    errors.append({'path': str(folder.relative_to(root)), 'reason': 'depth_limit'})
                    continue
                try:
                    children = []
                    fd = secure_directory(folder)
                    try:
                        observed.append((folder, signature(os.fstat(fd))))
                        with os.scandir(fd) as directory:
                            for child in directory:
                                self.check()
                                if len(children) + len(files) + len(pending) >= self.limits['files']:
                                    raise InventoryError('file_count_limit')
                                children.append(folder / child.name)
                    finally:
                        os.close(fd)
                    children.sort(key=lambda p: p.name)
                except OSError as error:
                    errors.append({'path': str(folder.relative_to(root)), 'reason': type(error).__name__})
                    continue
                for path in children:
                    self.check()
                    name = path.relative_to(root).as_posix()
                    if len(files) + len(pending) >= self.limits['files']:
                        raise InventoryError('file_count_limit')
                    try:
                        info = anchored_stat(path)
                        observed.append((path, signature(info)))
                        if stat.S_ISDIR(info.st_mode):
                            pending.append((path, depth + 1))
                            continue
                        record = {'path': name, 'size': info.st_size}
                        files.append(record)
                        if not stat.S_ISREG(info.st_mode):
                            raise InventoryError('symlink_or_special_file')
                        if self.bytes + info.st_size > self.limits['max_bytes']:
                            raise InventoryError('hash_byte_limit')
                        digest = hashlib.sha256()
                        fd = secure_open(path)
                        with os.fdopen(fd, 'rb') as stream:
                            before = os.fstat(stream.fileno())
                            if not stat.S_ISREG(before.st_mode):
                                raise InventoryError('not_regular')
                            while True:
                                self.check()
                                chunk = stream.read(min(1024 * 1024, self.limits['max_bytes'] - self.bytes + 1))
                                if not chunk:
                                    break
                                self.bytes += len(chunk)
                                if self.bytes > self.limits['max_bytes']:
                                    raise InventoryError('hash_byte_limit')
                                digest.update(chunk)
                            if signature(before) != signature(os.fstat(stream.fileno())) or signature(before) != signature(anchored_stat(path)):
                                raise InventoryError('changed_during_read')
                        record.update(status='HASHED', sha256=digest.hexdigest())
                    except (OSError, InventoryError) as error:
                        reason = str(error) if isinstance(error, InventoryError) else type(error).__name__
                        errors.append({'path': name, 'reason': reason})
                        if files and files[-1]['path'] == name:
                            files[-1]['status'] = 'UNKNOWN'
        except (InventoryError, KeyboardInterrupt) as error:
            if isinstance(error, KeyboardInterrupt):
                self.cancelled = True
            errors.append({'path': '.', 'reason': 'cancelled' if self.cancelled else str(error)})
        for path, original in observed:
            try:
                self.check()
            except InventoryError as error:
                errors.append({'path': '.', 'reason': str(error)})
                break
            try:
                if signature(anchored_stat(path)) != original:
                    errors.append({'path': str(path.relative_to(root)), 'reason': 'changed_during_inventory'})
            except (OSError, InventoryError) as error:
                errors.append({'path': str(path.relative_to(root)), 'reason': str(error) if isinstance(error, InventoryError) else type(error).__name__})
        files.sort(key=lambda item: item['path'])
        return {'files': files, 'errors': errors, 'complete': not errors,
                'sha256': sha(canonical(files)) if not errors else None}

    def project(self, root, library, ident):
        entry = {'case_id': sha(f'{library}/{ident}'.encode())[:24], 'library_id': library,
                 'workshop_id': ident, 'private_path': str(root), 'classification': 'missing',
                 'declared_type': None, 'applicability': 'UNKNOWN', 'detected_type': None, 'runtime_status': 'NOT_RUN',
                 'rendering': 'UNKNOWN', 'parse_status': 'NOT_RUN',
                 'static_load_status': 'UNKNOWN', 'reasons': [], 'features': [],
                 'feature_unknowns': ['No engine parser or runtime probe was run.'],
                 'dependency_fingerprint': {'scope': 'PROJECT_ONLY_PARTIAL', 'reason': 'Shared asset dependencies and runtime inputs are not resolved.'}}
        try:
            root_info = anchored_stat(root)
            valid_directory = stat.S_ISDIR(root_info.st_mode)
        except (OSError, InventoryError):
            valid_directory = False
        if not valid_directory:
            entry['reasons'].append('missing_directory_or_symlink')
            entry['content'] = {'complete': False, 'sha256': None, 'files': [], 'errors': []}
            return entry
        entry['content'] = self.tree(root)
        try:
            self.check()
            data = bounded_read(root / 'project.json', self.limits['metadata_bytes'])
            entry['project_sha256'] = sha(data)
            hashed_metadata = next((item.get('sha256') for item in entry['content']['files']
                                    if item['path'] == 'project.json'), None)
            if hashed_metadata != entry['project_sha256']:
                entry['content']['complete'] = False
                entry['content']['sha256'] = None
                entry['content']['errors'].append({'path': 'project.json', 'reason': 'metadata_changed_after_tree_hash'})
            json_depth(data, self.limits['json_depth'])
            project = json.loads(data)
            if not isinstance(project, dict):
                raise InventoryError('project_not_object')
            for field in ('dependency', 'preset', 'snapshotformat', 'snapshotoverlay'):
                if field in project:
                    entry['features'].append({'fact': 'metadata_field', 'field': field,
                                              'shape': type(project[field]).__name__,
                                              'evidence': 'project.json#/' + field})
            declared = project.get('type')
            entry['declared_type'] = declared
            if not isinstance(declared, str):
                raise InventoryError('missing_type' if 'type' not in project else 'type_not_string')
            kind = declared.lower()
            entry['classification'] = kind if kind in ('scene', 'video', 'web', 'application') else 'unknown'
            entry['parse_status'] = 'STATIC_JSON_OK'
            file = project.get('file')
            entry['entrypoint'] = file
            if not safe_entry(file):
                raise InventoryError('unsafe_or_missing_entrypoint')
            entry['detected_type'] = {'.html': 'web', '.htm': 'web', '.mp4': 'video',
                                      '.webm': 'video', '.exe': 'application', '.json': 'scene'}.get(Path(file).suffix.lower(), 'unknown')
            properties = project.get('general', {}).get('properties', {}) if isinstance(project.get('general', {}), dict) else {}
            entry['features'] += [{'fact': 'declared_type', 'value': declared, 'evidence': 'project.json#/type'},
                                 {'fact': 'entry_extension', 'value': Path(file).suffix.lower(), 'evidence': 'project.json#/file'},
                                 {'fact': 'property_count', 'value': len(properties) if isinstance(properties, dict) else None,
                                  'evidence': 'project.json#/general/properties'}]
            if kind == 'application':
                entry['static_load_status'] = 'UNSUPPORTED'
                entry['reasons'].append('source:wlr-content/project.rs:load_project rejects application execution/embedding')
            elif kind not in ('scene', 'video', 'web'):
                entry['static_load_status'] = 'UNSUPPORTED'
                entry['reasons'].append('source:wlr-content/project.rs:load_project rejects unknown wallpaper type')
            else:
                entry['reasons'].append('static metadata does not establish load or rendering support')
            entry['features'].append({'fact': 'file_extensions', 'value': dict(Counter(Path(f['path']).suffix.lower() for f in entry['content']['files'])), 'evidence': 'content.files'})
            if any(f['path'].endswith('.pkg') for f in entry['content']['files']):
                entry['feature_unknowns'].append('Package contents opaque; no extraction or semantic feature claims.')
        except (OSError, ValueError, InventoryError, RecursionError) as error:
            entry['classification'] = ('unknown' if isinstance(error, InventoryError) and str(error) in ('time_limit', 'cancelled')
                                       else 'missing' if isinstance(error, FileNotFoundError) else 'invalid')
            entry['parse_status'] = 'ERROR'
            entry['static_load_status'] = 'ERROR'
            entry['reasons'].append(str(error) if isinstance(error, InventoryError) else type(error).__name__)
        return entry


def inventory(roots, limits, shared_assets=None):
    before = source_snapshot()
    scanner = Scanner(limits)
    report = {'schema_version': 1, 'generator': 'tools/local_corpus.py', 'source_snapshot': before,
              'limits': limits, 'roots': [], 'discovery_errors': [], 'entries': []}
    pending = list(roots)
    seen = set()
    while pending:
        try:
            scanner.check()
        except InventoryError as error:
            report['discovery_errors'].append({'reason': str(error)})
            break
        candidate = pending.pop(0)
        try:
            root = Path(candidate).expanduser().resolve(strict=True)
        except (OSError, ValueError, RuntimeError) as error:
            report['discovery_errors'].append({'reason': type(error).__name__,
                                               'root_input': str(candidate)})
            continue
        if root in seen:
            continue
        if len(seen) >= limits.get('libraries', 64):
            report['discovery_errors'].append({'reason': 'library_count_limit'})
            break
        seen.add(root)
        library = sha(str(root).encode())[:16]
        info = {'library_id': library, 'private_path': str(root), 'manifests': {}}
        report['roots'].append(info)
        steamapps = root / 'steamapps'
        for name in ('libraryfolders.vdf', 'workshop/appworkshop_431960.acf'):
            path = steamapps / name
            try:
                raw = bounded_read(path, limits['metadata_bytes'])
                info['manifests'][name] = {'sha256': sha(raw)}
                parsed = vdf(raw)
                if name == 'libraryfolders.vdf':
                    folders = parsed.get('libraryfolders', {})
                    if not isinstance(folders, dict):
                        raise InventoryError('libraryfolders_not_object')
                    for item in folders.values():
                        value = item.get('path') if isinstance(item, dict) else item
                        if isinstance(value, str):
                            pending.append(Path(value))
                else:
                    app = parsed.get('AppWorkshop', {})
                    if not isinstance(app, dict):
                        raise InventoryError('AppWorkshop_not_object')
                    installed, details = app.get('WorkshopItemsInstalled', {}), app.get('WorkshopItemDetails', {})
                    if not isinstance(installed, dict) or not isinstance(details, dict):
                        raise InventoryError('workshop_items_not_object')
                    info['manifest_ids'] = sorted(set(installed) | set(details))
            except (OSError, ValueError, InventoryError, RecursionError) as error:
                reason = str(error) if isinstance(error, InventoryError) else type(error).__name__
                report['discovery_errors'].append({'library_id': library, 'path': name, 'reason': reason})
        content = steamapps / 'workshop/content/431960'
        ids = set(info.get('manifest_ids', []))
        try:
            fd = secure_directory(content)
            try:
                with os.scandir(fd) as directory:
                    for item in directory:
                        scanner.check()
                        if item.name not in ids and len(ids) >= limits.get('projects', 10000):
                            report['discovery_errors'].append({'library_id': library, 'reason': 'project_count_limit'})
                            break
                        ids.add(item.name)
            finally:
                os.close(fd)
        except (OSError, InventoryError) as error:
            report['discovery_errors'].append({'library_id': library, 'path': 'workshop/content/431960', 'reason': str(error) if isinstance(error, InventoryError) else type(error).__name__})
        if len(ids) > limits.get('projects', 10000):
            report['discovery_errors'].append({'library_id': library, 'reason': 'manifest_project_count_limit'})
            ids = set(sorted(ids)[:limits.get('projects', 10000)])
        for ident in sorted(ids):
            if not safe_entry(ident) or '/' in ident:
                report['discovery_errors'].append({'library_id': library, 'path': 'manifest', 'reason': 'unsafe_workshop_id', 'untrusted_id': ident})
                continue
            report['entries'].append(scanner.project(content / ident, library, ident))
    report['entries'].sort(key=lambda e: (e['library_id'], e['workshop_id']))
    counts = Counter(e['classification'] for e in report['entries'])
    duplicates = Counter(e['workshop_id'] for e in report['entries'])
    for entry in report['entries']:
        entry['duplicate_id_count'] = duplicates[entry['workshop_id']]
    if shared_assets is not None:
        shared = Path(shared_assets).resolve()
        report['shared_assets'] = {'private_path': str(shared), 'content': scanner.tree(shared)}
        for entry in report['entries']:
            entry['dependency_fingerprint']['shared_assets_manifest_sha256'] = report['shared_assets']['content']['sha256']
            entry['dependency_fingerprint']['reason'] = 'Project and candidate shared tree hashed separately; actual dependency resolution and runtime inputs remain unverified.'
    try:
        scanner.check()
    except InventoryError as error:
        report['discovery_errors'].append({'reason': str(error), 'phase': 'finalization'})
    after = source_snapshot()
    report['source_unchanged'] = before == after
    if before != after:
        report['source_snapshot_after'] = after
    report['summary'] = {'entries': len(report['entries']), 'classifications': dict(sorted(counts.items())),
                         'discovery_complete': not report['discovery_errors'],
                         'project_hashes_complete': all(e['content']['complete'] for e in report['entries']),
                         'shared_assets_requested': shared_assets is not None,
                         'shared_assets_complete': report.get('shared_assets', {}).get('content', {}).get('complete') if shared_assets is not None else None,
                         'hashes_complete': all(e['content']['complete'] for e in report['entries']) and (shared_assets is None or report['shared_assets']['content']['complete']),
                         'inventory_complete': not report['discovery_errors'] and not (scanner.cancelled or CANCELLED),
                         'error_entries': sum(bool(e['reasons']) and e['parse_status'] == 'ERROR' for e in report['entries']),
                         'runtime_status': 'NOT_RUN', 'rendering_pass': 0,
                         'hashed_bytes': scanner.bytes, 'cancelled': scanner.cancelled or CANCELLED}
    return report



def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('command', choices=['inventory'])
    parser.add_argument('--steam-root', action='append', type=Path)
    parser.add_argument('--output', type=Path)
    parser.add_argument('--shared-assets', type=Path)
    parser.add_argument('--max-bytes', type=int, default=64 * 1024 ** 3)
    parser.add_argument('--timeout', type=float, default=600)
    args = parser.parse_args()
    if args.max_bytes < 0 or not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error('budgets must be nonnegative bytes and positive timeout')
    roots = args.steam_root or [Path.home() / '.local/share/Steam', Path.home() / '.steam/steam']
    output = args.output or ROOT / 'artifacts/local-corpus' / (datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ') + '-' + uuid.uuid4().hex)
    output.mkdir(parents=True, exist_ok=False, mode=0o700)
    limits = {'metadata_bytes': 8 * 1024 ** 2, 'json_depth': 128, 'depth': 32,
              'files': 100000, 'projects': 10000, 'libraries': 64, 'max_bytes': args.max_bytes, 'timeout': args.timeout}
    def cancel(_signum, _frame):
        global CANCELLED
        CANCELLED = True
    signal.signal(signal.SIGINT, cancel)
    report = inventory(roots, limits, args.shared_assets)
    path = output / 'inventory.json'
    path.write_text(json.dumps(report, indent=2) + '\n')
    path.chmod(0o600)
    (output / 'summary.json').write_text(json.dumps(report['summary'], indent=2) + '\n')
    print(json.dumps(report['summary'], sort_keys=True))
    print('Private report:', path)
    return 0 if not CANCELLED and report['source_unchanged'] and report['summary']['discovery_complete'] and report['summary']['hashes_complete'] else 2


if __name__ == '__main__':
    raise SystemExit(main())
