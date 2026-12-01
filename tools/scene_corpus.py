#!/usr/bin/env python3
"""Private Scene-only CPU load probes; never invokes the wallpaper application."""
import argparse
import hashlib
import re
import stat
from collections import Counter
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import resource
import signal
import subprocess
import time
import uuid

import local_corpus as corpus

ROOT = Path(__file__).resolve().parents[1]
BUILD_ARGV = ['tools/dev', 'cargo', 'build', '--release', '--locked', '-p', 'wlr-shader-worker', '--example', 'inspect']

WORKER_BUILD_ARGV = ['tools/dev', 'cargo', 'build', '--locked', '--offline', '-p', 'wlr-shader-worker', '--release', '--bin', 'wlr-shader-worker', '--example', 'inspect']


def relevant_sources():
    names = ['Cargo.lock', 'Cargo.toml', 'rust-toolchain.toml']
    for crate in ('wlr-content', 'wlr-shader-worker'):
        names.append(f'crates/{crate}/Cargo.toml')
        names += [str(path.relative_to(ROOT)) for path in (ROOT / 'crates' / crate).rglob('*.rs')]
    return {name: corpus.sha(corpus.bounded_read(ROOT / name, 32 * 1024 ** 2)) for name in sorted(names)}


def generator_sources():
    names = ['tools/scene_corpus.py', 'tools/local_corpus.py', 'tools/tests/test_scene_corpus.py']
    return {name: corpus.sha(corpus.bounded_read(ROOT / name, 4 * 1024 ** 2)) for name in names}


def provenance(binary, expected_sha, receipt_path, worker_guard=None):
    receipt_raw = corpus.bounded_read(receipt_path, 16 * 1024 ** 2)
    receipt = json.loads(receipt_raw)
    if receipt.get('status') != 'pass' or receipt.get('exit_code') != 0 or receipt.get('argv') not in ([WORKER_BUILD_ARGV] if worker_guard else [BUILD_ARGV, WORKER_BUILD_ARGV]) or receipt.get('cleanup_complete') is not True or receipt.get('changed_sources') != []:
        raise corpus.InventoryError('unaccepted_example_build_receipt')
    log = corpus.bounded_read(receipt_path.parent / 'command.log', 64 * 1024 ** 2)
    if corpus.sha(log) != receipt.get('log_sha256') or len(log) != receipt.get('log_bytes'):
        raise corpus.InventoryError('build_log_integrity_mismatch')
    current = relevant_sources()
    recorded = receipt.get('source_manifest', {})
    for name, digest in current.items():
        item = recorded.get(name)
        if (item.get('sha256') if isinstance(item, dict) else item) != digest:
            raise corpus.InventoryError('relevant_source_changed_since_build')
    actual = worker_guard.binding()['sha256'] if worker_guard else corpus.sha(corpus.bounded_read(binary, 512 * 1024 ** 2))
    if actual != expected_sha:
        raise corpus.InventoryError('immutable_example_sha_mismatch')
    return {'binary_sha256': actual, 'build_receipt_sha256': corpus.sha(receipt_raw),
            'build_argv': receipt['argv'], 'relevant_sources': current,
            'binary_binding': 'Operator-supplied immutable SHA; target-to-copy transfer attestation is separate evidence.',
            'relevant_source_sha256': corpus.sha(corpus.canonical(current))}


class WorkerGuard:
    """Read pin; caller's external procfd remains the execution authority."""
    def __init__(self, path, expected_sha):
        self.path = str(path)
        self.fd = None
        if len(self.path) > 4096 or not re.fullmatch(r'/proc/[1-9][0-9]*/fd/[0-9]+', self.path):
            raise corpus.InventoryError('worker_requires_exact_external_procfd')
        if not re.fullmatch(r'[0-9a-f]{64}', expected_sha):
            raise corpus.InventoryError('invalid_worker_sha256')
        self.expected_sha = expected_sha
        self.fd = os.open(self.path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC)
        try:
            self.initial = self.binding()
        except BaseException:
            self.close()
            raise

    def close(self):
        if self.fd is not None:
            os.close(self.fd)
            self.fd = None

    def binding(self):
        before = os.fstat(self.fd)
        if (not stat.S_ISREG(before.st_mode) or before.st_uid not in (0, os.geteuid())
                or before.st_mode & 0o6022 or not before.st_mode & 0o111
                or before.st_size > 512 * 1024 ** 2):
            raise corpus.InventoryError('invalid_trusted_worker_metadata')
        digest = hashlib.sha256()
        offset = 0
        while True:
            chunk = os.pread(self.fd, min(1024 ** 2, 512 * 1024 ** 2 + 1 - offset), offset)
            if not chunk:
                break
            if offset == 0 and chunk[:4] != b'\x7fELF':
                raise corpus.InventoryError('worker_not_elf')
            offset += len(chunk)
            if offset > 512 * 1024 ** 2:
                raise corpus.InventoryError('worker_byte_limit')
            digest.update(chunk)
        if offset < 4:
            raise corpus.InventoryError('worker_not_elf')
        after = os.fstat(self.fd)
        # Follow only this explicit capability, never recover its filesystem name.
        external = os.stat(self.path)
        signature = corpus.signature(before)
        if signature != corpus.signature(after) or signature != corpus.signature(external):
            raise corpus.InventoryError('worker_capability_binding_changed')
        result = {'sha256': digest.hexdigest(), 'signature': list(signature)}
        if result['sha256'] != self.expected_sha or (hasattr(self, 'initial') and result != self.initial):
            raise corpus.InventoryError('worker_capability_binding_changed')
        return result


def limits():
    resource.setrlimit(resource.RLIMIT_CPU, (10, 10))
    resource.setrlimit(resource.RLIMIT_AS, (4 * 1024 ** 3, 4 * 1024 ** 3))
    resource.setrlimit(resource.RLIMIT_FSIZE, (1024 ** 2, 1024 ** 2))
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))


def run_case(argv, directory, timeout):
    if not math.isfinite(timeout) or timeout <= 0:
        raise corpus.InventoryError('invalid_case_timeout')
    child = None
    status = 'ERROR'
    code = None
    with (directory / 'stdout.log').open('xb') as stdout, (directory / 'stderr.log').open('xb') as stderr:
        try:
            child = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
                                     start_new_session=True, preexec_fn=limits,
                                     env={'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8'})
            deadline = time.monotonic() + timeout
            # WNOWAIT retains the leader (including its PID) until group retirement.
            # Popen.poll()/wait() here would reap it before killpg and permit PID reuse.
            while True:
                exited = os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
                if exited is not None:
                    status = 'EXITED'
                    break
                if corpus.CANCELLED:
                    status = 'CANCELLED'
                    break
                if time.monotonic() >= deadline:
                    status = 'TIMEOUT'
                    break
                time.sleep(0.01)
        finally:
            if child is not None:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                code = child.wait(timeout=5)
    return {'process_status': status, 'exit_code': code, 'direct_child_reaped': child is not None}


def compare_tree(scanner, path, expected):
    actual = scanner.tree(path)
    return actual['complete'] and expected.get('complete') and actual['sha256'] == expected.get('sha256'), actual


def probe(data, binary, expected_sha, receipt, directory, timeout=300, case_timeout=10, expected_scene_count=None, shader_worker=None, shader_worker_sha256=None, shader_worker_receipt=None):
    if not all(math.isfinite(value) and value > 0 for value in (timeout, case_timeout)):
        raise corpus.InventoryError('invalid_probe_timeout')
    worker_values = (shader_worker, shader_worker_sha256, shader_worker_receipt)
    worker_mode = all(value is not None for value in worker_values)
    if any(value is not None for value in worker_values) and not worker_mode:
        raise corpus.InventoryError('worker_options_all_or_none')
    if worker_mode and not 31 <= case_timeout <= timeout <= 86400:
        raise corpus.InventoryError('worker_requires_31s_case_fitting_total_at_most_24h')
    deadline = time.monotonic() + timeout
    scanner_limits = dict(data['limits'], timeout=timeout, max_bytes=64 * 1024 ** 3)
    scanner = corpus.Scanner(scanner_limits)
    entries = [{'case_id': e['case_id'], 'private_project_path': e['private_path'],
                'project_fingerprint': e['content'].get('sha256'), 'load_status': 'UNKNOWN',
                'process_status': 'NOT_RUN', 'runtime_status': 'NOT_RUN', 'rendering': 'UNKNOWN'}
               for e in data['entries'] if e['classification'] == 'scene']
    by_id = {e['case_id']: e for e in data['entries']}
    report = {'schema_version': 1, 'generator': 'tools/scene_corpus.py',
              'generator_sources': generator_sources(),
              'selector': {'classification': 'scene', 'case_ids': [e['case_id'] for e in entries],
                           'case_ids_sha256': corpus.sha(corpus.canonical([e['case_id'] for e in entries])),
                           'expected_count': expected_scene_count if expected_scene_count is not None else len(entries)},
              'cor_source_snapshot': data['source_snapshot'], 'current_source_snapshot': corpus.source_snapshot(),
              'limits': {'total_seconds': timeout, 'case_seconds': case_timeout, 'cpu_seconds': 10,
                         'address_space_bytes': 4 * 1024 ** 3, 'output_bytes_per_stream': 1024 ** 2},
              'entries': entries, 'errors': [], 'runtime_status': 'NOT_RUN', 'rendering': 'UNKNOWN'}
    worker_guard = None
    def check_worker_binding():
        try:
            return worker_guard.binding()
        except (OSError, corpus.InventoryError):
            report['worker_provenance_uncertainty'] = True
            raise
    try:
        if not entries or (expected_scene_count is not None and len(entries) != expected_scene_count):
            raise corpus.InventoryError('empty_or_unexpected_scene_selector')
        proof = provenance(binary, expected_sha, receipt)
        report['provenance'] = proof
        if worker_mode:
            worker_guard = WorkerGuard(shader_worker, shader_worker_sha256)
            worker_proof = provenance(shader_worker, shader_worker_sha256, shader_worker_receipt, worker_guard)
            report['worker_provenance'] = worker_proof
            report['worker_binding_before'] = worker_guard.initial
            report['worker_authority'] = 'Caller retains exact external procfd guard for entire probe; read pin is verification only; ENV watcher required.'
            report['worker_cleanup_scope'] = 'Inspect direct-child reap does not prove separate-group worker cleanup; normal JSON is host-reported only.'
            for entry in entries:
                entry['worker_cleanup'] = 'NOT_RUN'
        shared = data.get('shared_assets')
        if not shared or not shared['content'].get('complete'):
            raise corpus.InventoryError('accepted_complete_shared_manifest_required')
        shared_path = Path(shared['private_path'])
        matches, actual = compare_tree(scanner, shared_path, shared['content'])
        report['shared_before'] = actual
        if not matches:
            raise corpus.InventoryError('shared_inputs_stale_before_probe')
        worker_abort = False
        for entry in entries:
            if worker_abort:
                entry['reason'] = 'prior_worker_cleanup_unconfirmed'
                continue
            if worker_mode and deadline - time.monotonic() < 31:
                entry['reason'] = 'insufficient_worker_case_budget'
                continue
            if corpus.CANCELLED or time.monotonic() >= deadline:
                entry['reason'] = 'cancelled_or_total_timeout'
                continue
            original = by_id[entry['case_id']]
            project = Path(original['private_path'])
            matches, before = compare_tree(scanner, project, original['content'])
            entry['input_before'] = {'complete': before['complete'], 'sha256': before['sha256'], 'errors': before['errors']}
            if not matches:
                entry['reason'] = 'project_inputs_stale_before_probe'
                continue
            output = directory / entry['case_id']
            output.mkdir(mode=0o700)
            if worker_guard:
                entry['worker_binding_before'] = check_worker_binding()
            argv = [str(binary), '--json']
            if worker_mode:
                argv += ['--shader-worker', str(shader_worker)]
            argv += [str(project), str(shared_path)]
            entry['argv'] = argv
            if worker_mode and deadline - time.monotonic() < 31:
                entry['reason'] = 'insufficient_worker_case_budget'
                continue
            try:
                entry.update(run_case(argv, output, min(case_timeout, max(0.001, deadline - time.monotonic()))))
                raw = corpus.bounded_read(output / 'stdout.log', 1024 ** 2)
                error = corpus.bounded_read(output / 'stderr.log', 1024 ** 2)
                entry['stdout_sha256'], entry['stderr_sha256'] = corpus.sha(raw), corpus.sha(error)
                entry['logs'] = output.name
                if entry['process_status'] == 'EXITED':
                    record = json.loads(raw)
                    if not isinstance(record, dict):
                        raise corpus.InventoryError('example_json_not_object')
                    status = record.get('status')
                    if record.get('schema_version') != 1 or status not in ('LOAD_SUPPORTED', 'UNSUPPORTED', 'ERROR'):
                        raise corpus.InventoryError('invalid_example_json')
                    expected_exit = 0 if status == 'LOAD_SUPPORTED' else 1
                    if entry['exit_code'] != expected_exit:
                        raise corpus.InventoryError('example_status_exit_disagreement')
                    entry['load_status'] = status
                    entry['result'] = record
                    if worker_mode:
                        if record.get('kind') == 'cleanup_unconfirmed':
                            raise corpus.InventoryError('worker_cleanup_unconfirmed')
                        entry['worker_cleanup'] = 'HOST_REPORTED_CONFIRMED'
            except (OSError, ValueError, corpus.InventoryError, subprocess.SubprocessError) as error:
                entry['load_status'] = 'UNKNOWN'
                entry['reason'] = str(error) if isinstance(error, corpus.InventoryError) else type(error).__name__
            if worker_guard:
                entry['worker_binding_after'] = check_worker_binding()
                if entry['load_status'] == 'UNKNOWN':
                    entry['worker_cleanup'] = 'UNCONFIRMED'
                    worker_abort = True
            matches, after = compare_tree(scanner, project, original['content'])
            entry['input_after'] = {'complete': after['complete'], 'sha256': after['sha256'], 'errors': after['errors']}
            if not matches:
                entry['load_status'] = 'UNKNOWN'
                entry['reason'] = 'project_inputs_changed_during_probe'
        matches, after = compare_tree(scanner, shared_path, shared['content'])
        report['shared_after'] = after
        if not matches:
            raise corpus.InventoryError('shared_inputs_changed_during_probe')
        if worker_guard:
            report['worker_binding_after'] = check_worker_binding()
            try:
                if provenance(shader_worker, shader_worker_sha256, shader_worker_receipt, worker_guard) != worker_proof:
                    raise corpus.InventoryError('worker_provenance_changed_during_probe')
            except (OSError, ValueError, KeyError, TypeError, corpus.InventoryError):
                report['worker_provenance_uncertainty'] = True
                raise
        if provenance(binary, expected_sha, receipt) != proof:
            raise corpus.InventoryError('build_provenance_changed_during_probe')
        if generator_sources() != report['generator_sources']:
            raise corpus.InventoryError('generator_changed_during_probe')
    except (OSError, ValueError, KeyError, TypeError, corpus.InventoryError) as error:
        reason = str(error) if isinstance(error, corpus.InventoryError) else type(error).__name__
        report['errors'].append(reason)
        for entry in entries:
            entry['load_status'] = 'UNKNOWN'
            entry['reason'] = reason
            if report.get('worker_provenance_uncertainty') and entry['process_status'] != 'NOT_RUN':
                entry['worker_cleanup'] = 'UNCONFIRMED'
    finally:
        if worker_guard:
            worker_guard.close()
    report['summary'] = {'scene_entries': len(entries), 'load_statuses': dict(Counter(e['load_status'] for e in entries)),
                         'process_statuses': dict(Counter(e['process_status'] for e in entries)),
                         'runtime_status': 'NOT_RUN', 'rendering_pass': 0, 'cancelled': corpus.CANCELLED,
                         'evidence_complete': not report['errors'] and not corpus.CANCELLED
                         and all(e['load_status'] != 'UNKNOWN' for e in entries)}
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--inventory', type=Path, required=True)
    parser.add_argument('--inventory-sha256', required=True)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--binary-sha256', required=True)
    parser.add_argument('--build-receipt', type=Path, required=True)
    parser.add_argument('--shader-worker')
    parser.add_argument('--shader-worker-sha256')
    parser.add_argument('--shader-worker-build-receipt', type=Path)
    parser.add_argument('--expected-scene-count', type=int, required=True)
    parser.add_argument('--output', type=Path)
    parser.add_argument('--timeout', type=float, default=300)
    parser.add_argument('--case-timeout', type=float, default=10)
    args = parser.parse_args()
    if args.expected_scene_count <= 0:
        parser.error('expected scene count must be positive')
    if not all(math.isfinite(value) and value > 0 for value in (args.timeout, args.case_timeout)):
        parser.error('timeouts must be finite and positive')
    worker_values = (args.shader_worker, args.shader_worker_sha256, args.shader_worker_build_receipt)
    if any(value is not None for value in worker_values) and not all(value is not None for value in worker_values):
        parser.error('worker options must be supplied together')
    if args.shader_worker and not 31 <= args.case_timeout <= args.timeout <= 86400:
        parser.error('worker mode requires31s <= case timeout <= total timeout <=86400s')
    raw = corpus.bounded_read(args.inventory, 256 * 1024 ** 2)
    if corpus.sha(raw) != args.inventory_sha256:
        parser.error('inventory SHA mismatch')
    data = json.loads(raw)
    output = args.output or ROOT / 'artifacts/local-corpus' / ('scene-' + datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%SZ') + '-' + uuid.uuid4().hex)
    output.mkdir(parents=True, exist_ok=False, mode=0o700)
    def cancel(_signum, _frame):
        corpus.CANCELLED = True
    signal.signal(signal.SIGINT, cancel)
    report = probe(data, args.binary.resolve(strict=True), args.binary_sha256, args.build_receipt,
                   output, args.timeout, args.case_timeout, args.expected_scene_count,
                   args.shader_worker, args.shader_worker_sha256, args.shader_worker_build_receipt)
    report['inventory_sha256'] = corpus.sha(raw)
    path = output / 'scene-load.json'
    path.write_text(json.dumps(report, indent=2) + '\n')
    path.chmod(0o600)
    print(json.dumps(report['summary'], sort_keys=True))
    print('Private report:', path)
    return 0 if report['summary']['evidence_complete'] else 2


if __name__ == '__main__':
    raise SystemExit(main())
