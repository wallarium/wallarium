"""Pure production-policy proof boundary controls; no child/device/media execution."""
import copy
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location('transport_controls', Path(__file__).with_name('test_transport_hw.py'))
controls = importlib.util.module_from_spec(spec)
spec.loader.exec_module(controls)
module = controls.module
base = module.base


def case(expectation, wait_policy='polling250us'):
    result = controls.full_cycle_case(True)
    policy = 'Software' if expectation == 'software' else 'HardwarePreferred'
    snapshot = {'backend': 'Vaapi' if expectation == 'hardware' else 'Software',
                'attempt': 2 if expectation == 'software-fallback' else 1,
                'first_frame_published': True,
                'fallback_reason': 'FirstFrameTimeout' if expectation == 'software-fallback' else None}
    result['prefix']['production_policy'] = policy
    for loop in result['prefix']['loops']:
        loop['backend_status'] = copy.deepcopy(snapshot)
    result['prefix']['last_backend_status'] = copy.deepcopy(snapshot)
    count = 4 if expectation == 'software-fallback' else 2
    records = []
    owners = {'999:1': {'pid': 999, 'starttime_ticks': 1, 'executable': '/mock/decoder'}}
    for index in range(count):
        failed = expectation == 'software-fallback' and index % 2 == 0
        pid = 77 + index
        record = {key: 0 for key in module.TRANSPORT_COUNTERS}
        record.update({key: 0 for key in module.READINESS_COUNTERS})
        record.update({'schema': 'worker-transport-v2', 'wait_policy': wait_policy,
                  'helper_pid': 999, 'native_pid': pid,
                  'reason': 'decode_error' if failed else 'eof', 'cleanup_ok': True, 'overflow': False})
        record.update(stdout_read_attempts=4 if failed else 96000, stderr_read_attempts=4 if failed else 1000,
                      stdout_positive_bytes=0 if failed else 480 * 33177600, stderr_positive_bytes=0 if failed else 32000,
                      stdout_eof_reads=0 if failed else 1, stderr_eof_reads=0 if failed else 1,
                      pending_zero_progress=4 if failed else 15, worker_sleep_count=4 if failed else 15,
                      worker_sleep_wall_ns=1000000 if failed else 3750000, frames=0 if failed else 480,
                      eof=0 if failed else 1)
        if wait_policy == 'readiness2ms':
            record.update(readiness_wait_count=record['worker_sleep_count'],
                          readiness_wait_wall_ns=record['worker_sleep_wall_ns'],
                          readiness_timeouts=record['worker_sleep_count'],
                          worker_sleep_count=0, worker_sleep_wall_ns=0)
        records.append(module.TRANSPORT_PREFIX + json.dumps(record))
        edge = {'renderD128_observed': expectation == 'hardware' or failed,
                'unknown': False, 'overflow': False, 'scanned_fds': 4}
        owners[f'{pid}:10'] = {'pid': pid, 'starttime_ticks': 10, 'executable': '/usr/bin/ffmpeg',
                              'first': {'at_monotonic': index + 1.0}, 'last': {'at_monotonic': index + 1.5},
                              'drm': {'positive_samples': int(edge['renderD128_observed']),
                                      'first': copy.deepcopy(edge), 'last': copy.deepcopy(edge)}}
    result['stderr'] = '\n'.join(records) + '\n'
    result['supervision']['process_counters']['owners'] = owners
    return result


def verify(result, expectation):
    cpu = controls.full_cycle_case()
    return module.verify_production_policy(result, controls.full_cycle_b3(cpu),
        cpu['cycles']['loops'][0]['frames'], cpu,
        'software' if expectation == 'software' else 'hardware-preferred', expectation, 'polling250us')


class ProductionPolicyTests(unittest.TestCase):
    def setUp(self):
        base.TERMINAL_REASON = None
        base.CANCELLED = False

    def tearDown(self):
        base.TERMINAL_REASON = None
        base.CANCELLED = False

    def test_v2_wait_policy_and_complete_counter_evidence_are_required(self):
        for policy in ('polling250us', 'readiness2ms'):
            actual = case('hardware', policy)
            rows = actual['stderr'].splitlines()
            self.assertEqual(module.production_attempt_evidence(actual, 'hardware', policy)['status'], 'matched')
            for fault in ('missing', 'boolean', 'sum', 'mixed', 'schema', 'policy', 'overflow'):
                broken = copy.deepcopy(actual)
                row = json.loads(rows[0].split(' ', 1)[1])
                if fault == 'missing': del row['readiness_ready']
                elif fault == 'boolean': row['readiness_ready'] = False
                elif fault == 'sum': row['readiness_errors'] += 1
                elif fault == 'mixed':
                    row['readiness_wait_count'] += 1
                    row['readiness_ready'] += 1
                    row['worker_sleep_count'] += 1
                elif fault == 'schema': row['schema'] = 'worker-transport-v1'
                elif fault == 'policy': row['wait_policy'] = 'unqualified'
                else: row['overflow'] = True
                broken['stderr'] = module.TRANSPORT_PREFIX + json.dumps(row) + '\n' + rows[1]
                with self.subTest(policy=policy, fault=fault):
                    self.assertEqual(module.production_attempt_evidence(broken, 'hardware', policy)['status'], 'UNKNOWN')
            for field in ('worker_sleep_count', 'worker_sleep_wall_ns'):
                for value in (False, 0.0, '0', -1, 1 << 64):
                    broken = copy.deepcopy(actual)
                    row = json.loads(rows[0].split(' ', 1)[1])
                    row[field] = value
                    broken['stderr'] = module.TRANSPORT_PREFIX + json.dumps(row) + '\n' + rows[1]
                    with self.subTest(policy=policy, field=field, value=value):
                        evidence = module.production_attempt_evidence(broken, 'hardware', policy)
                        self.assertEqual(evidence['status'], 'UNKNOWN')
                        self.assertEqual(evidence['reason'], 'attempt_numeric_counter_shape')
        self.assertEqual(module.production_attempt_evidence(case('hardware', 'readiness2ms'), 'hardware')['status'],
                         'matched')
        self.assertEqual(module.production_attempt_evidence(case('hardware'), 'hardware')['status'], 'UNKNOWN')

    def test_explicit_modes_do_not_overload_legacy_or_reference(self):
        self.assertEqual(module.cycle_helper_mode('cpu-reference'), 'cpu-reference')
        self.assertEqual(module.cycle_helper_mode('hardware'), 'hardware-cycles')
        self.assertEqual(module.cycle_helper_mode('hardware', 'software'), 'software-cycles')
        self.assertEqual(module.cycle_helper_mode('hardware', 'hardware-preferred'), 'hardware-preferred-cycles')
        with self.assertRaises(base.InventoryError):
            module.cycle_helper_mode('cpu-reference', 'hardware-preferred')

    def test_hardware_needs_both_status_and_independent_complete_drm_owners(self):
        actual = case('hardware')
        self.assertEqual(verify(actual, 'hardware')['status'], 'PRODUCTION_POLICY_PASS')
        for mutation in ('no-drm', 'partial-drm', 'wrong-backend', 'uncommitted'):
            broken = copy.deepcopy(actual)
            if mutation == 'no-drm':
                broken['supervision']['process_counters']['owners']['78:10']['drm']['positive_samples'] = 0
            elif mutation == 'partial-drm':
                for edge in ('first', 'last'):
                    broken['supervision']['process_counters']['owners']['78:10']['drm'][edge]['unknown'] = True
            elif mutation == 'wrong-backend':
                broken['prefix']['loops'][0]['backend_status']['backend'] = 'Software'
            else:
                broken['prefix']['loops'][0]['backend_status']['first_frame_published'] = False
            with self.subTest(mutation=mutation):
                self.assertNotEqual(verify(broken, 'hardware')['status'], 'PRODUCTION_POLICY_PASS')

    def test_software_and_explicit_fallback_snapshots_are_distinct_without_hardware_claim(self):
        for expectation in ('software', 'software-fallback'):
            result = verify(case(expectation), expectation)
            self.assertEqual(result['status'], 'PRODUCTION_POLICY_PASS')
            self.assertFalse(result['hardware_use_claim'])
            self.assertEqual(result['quality']['status'], 'CPU_CYCLES_QUALITY_PASS')
        late = case('software-fallback')
        records = late['stderr'].splitlines()
        record = json.loads(records[0].split(' ', 1)[1])
        record.update(frames=1, stdout_read_attempts=128, stdout_positive_bytes=33177600,
                      stderr_positive_bytes=1000)
        records[0] = module.TRANSPORT_PREFIX + json.dumps(record)
        late['stderr'] = '\n'.join(records)
        self.assertEqual(verify(late, 'software-fallback')['status'], 'PRODUCTION_POLICY_PASS')
        record.update(frames=0, stdout_positive_bytes=0, stderr_positive_bytes=0,
                      worker_sleep_count=3, worker_sleep_wall_ns=750000)
        records[0] = module.TRANSPORT_PREFIX + json.dumps(record)
        late['stderr'] = '\n'.join(records)
        self.assertEqual(verify(late, 'software-fallback')['status'], 'PRODUCTION_POLICY_PASS')
        for reason in ('MetadataNotEligible', 'StartupBudgetExpired', None):
            broken = case('software-fallback')
            broken['prefix']['loops'][0]['backend_status']['fallback_reason'] = reason
            self.assertEqual(verify(broken, 'software-fallback')['status'], 'FAILED')
        broken = case('software-fallback')
        broken['prefix']['loops'][0]['backend_status']['attempt'] = 1
        self.assertEqual(verify(broken, 'software-fallback')['status'], 'FAILED')

    def test_missing_pid_association_records_overlap_and_null_init_are_unknown(self):
        for mutation in ('missing-record', 'duplicate-record', 'missing-owner', 'overlap', 'null-init', 'overflow',
                         'missing-counter', 'bool-counter', 'huge-counter', 'success-frames-zero', 'success-eof-zero',
                         'success-errors-many', 'sleep-mismatch', 'failed-frames-too-many', 'late-frame-and-missed-sleep', 'extra-owner'):
            broken = case('software-fallback')
            records = broken['stderr'].splitlines()
            if mutation == 'missing-record':
                records.pop()
            elif mutation == 'duplicate-record':
                records.append(records[0])
            elif mutation == 'missing-owner':
                del broken['supervision']['process_counters']['owners']['77:10']
            elif mutation == 'extra-owner':
                broken['supervision']['process_counters']['owners']['88:20'] = {
                    'pid': 88, 'starttime_ticks': 20, 'executable': '/usr/bin/ffmpeg'}
            elif mutation == 'overlap':
                broken['supervision']['process_counters']['owners']['78:10']['first']['at_monotonic'] = 1.1
            else:
                success_mutation = mutation in ('success-frames-zero', 'success-eof-zero', 'success-errors-many', 'sleep-mismatch')
                at = 1 if success_mutation else 0
                record = json.loads(records[at].split(' ', 1)[1])
                if mutation == 'null-init':
                    record.update({key: 0 for key in module.TRANSPORT_COUNTERS})
                    record.update(reason='start_error', native_pid=None, cleanup_ok=None)
                    broken['prefix']['loops'][0]['backend_status']['fallback_reason'] = 'StartFailure'
                elif mutation == 'missing-counter':
                    del record['stdout_read_attempts']
                elif mutation == 'bool-counter':
                    record['errors'] = False
                elif mutation == 'huge-counter':
                    record['errors'] = 1 << 64
                elif mutation == 'success-frames-zero':
                    record['frames'] = 0
                elif mutation == 'success-eof-zero':
                    record['eof'] = 0
                elif mutation == 'success-errors-many':
                    record['errors'] = 999
                elif mutation == 'sleep-mismatch':
                    record['worker_sleep_count'] += 1
                elif mutation == 'late-frame-and-missed-sleep':
                    record.update(frames=1, stdout_read_attempts=128, stdout_positive_bytes=33177600,
                                  stderr_positive_bytes=1000, worker_sleep_count=3)
                elif mutation == 'failed-frames-too-many':
                    record['frames'] = 2
                else:
                    record['overflow'] = True
                records[at] = module.TRANSPORT_PREFIX + json.dumps(record)
            broken['stderr'] = '\n'.join(records)
            with self.subTest(mutation=mutation):
                self.assertEqual(verify(broken, 'software-fallback')['status'], 'UNKNOWN')

    def test_complete_tail_quality_and_retirement_still_gate_policy(self):
        broken = case('software-fallback')
        broken['cycles']['loops'][1]['frames'][479]['sha256'] = 'f' * 64
        with self.assertRaisesRegex(base.InventoryError, '479:sha256'):
            verify(broken, 'software-fallback')
        broken = case('software')
        broken['prefix']['loops'][0]['children_before_restart'] = [88]
        with self.assertRaises(base.RetirementError):
            verify(broken, 'software')
        broken = case('hardware')
        broken['prefix']['last_backend_status']['attempt'] = 2
        self.assertEqual(verify(broken, 'hardware')['status'], 'FAILED')

    def test_mocked_main_policy_mismatch_retains_one_case_and_full43_denominator(self):
        import hashlib
        import sys
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            entries = [{'case_id': f'{n:024x}', 'classification': 'video'} for n in range(42)]
            entries.append({'case_id': module.CYCLE_4K, 'classification': 'video'})
            raw = json.dumps({'entries': entries}).encode()
            inventory = root / 'inventory.json'
            inventory.write_bytes(raw)
            tool = root / 'mock-tool'
            tool.write_bytes(b'not executable; no subprocess runs')
            output = root / 'out'
            cpu = controls.full_cycle_case()
            candidate = case('software-fallback', 'readiness2ms')
            original_open = base.secure_open
            def open_tool(path):
                return original_open(tool if str(path) in ('/usr/bin/ffmpeg', '/usr/bin/ffprobe') else path)
            argv = ['transport_cycle_profile.py', '--inventory', str(inventory),
                    '--inventory-sha256', hashlib.sha256(raw).hexdigest(), '--decoder', str(tool),
                    '--expected-decoder-sha256', hashlib.sha256(tool.read_bytes()).hexdigest(),
                    '--expected-video-count', '43', '--reference-receipt', 'mock-b3',
                    '--reference-cycle-facts', 'mock-old480', '--cycle-source', 'hardware',
                    '--cpu-reference-receipt', 'mock-cpu', '--cpu-reference-sha256', '1' * 64,
                    '--production-policy', 'hardware-preferred', '--expect-backend', 'hardware',
                    '--timeout', '90', '--output', str(output)]
            with mock.patch.dict(os.environ), mock.patch.object(sys, 'argv', argv), \
                    mock.patch.object(base, 'secure_open', side_effect=open_tool), \
                    mock.patch.object(base, 'run_owned', return_value=(0, b'mocked version', b'')) as spawned, \
                    mock.patch.object(module, 'hw_reference', return_value=controls.full_cycle_b3(cpu)), \
                    mock.patch.object(module, 'read_pinned', return_value=(b'', {})), \
                    mock.patch.object(module, 'load_cycle_facts', return_value=(cpu['cycles']['loops'][0]['frames'], {})), \
                    mock.patch.object(module, 'load_cpu_reference', return_value=(cpu, {})), \
                    mock.patch.object(module, 'recheck_pin'), \
                    mock.patch.object(module, 'decode_case', return_value=candidate) as decoded:
                self.assertEqual(module.main(cycle_mode=True, diagnostic_4k=True), 2)
                self.assertEqual(spawned.call_count, 2, 'mocked versions only; no native processes')
                self.assertEqual(decoded.call_count, 1)
                self.assertEqual(decoded.call_args.kwargs['production_policy'], 'hardware-preferred')
                self.assertEqual(os.environ['WLR_VIDEO_TRANSPORT_TRACE'], '1')
            receipt = json.loads((output / 'receipt.json').read_text())
            self.assertFalse(receipt['complete'])
            self.assertEqual(receipt['expected_wait_policy'], 'readiness2ms')
            self.assertEqual((receipt['denominator'], receipt['all_video_denominator']), (1, 43))
            self.assertEqual(receipt['results'][0]['cycle_verification']['status'], 'FAILED')
            self.assertEqual(receipt['scope'], 'PRIVATE_PRODUCTION_POLICY_TWO_EOF_FULL_SHA')
            self.assertEqual(json.loads((output / (module.CYCLE_4K + '.json')).read_text()), receipt['results'][0])


if __name__ == '__main__':
    unittest.main()
