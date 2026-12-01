"""Pure schedule/accounting controls; no engine, media, desktop or GPU execution."""
from pathlib import Path
import json
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import performance_protocol as protocol


HASH = 'a' * 64
SCOPE = '/user.slice/owned-engine.scope'
CEF = '/user.slice/owned-cef.scope'
CLOCK_DOMAIN = {'clock': 'CLOCK_MONOTONIC', 'boot_id': 'boot', 'namespace_dev': 4,
                'namespace_ino': 5, 'namespace_offsets': ['monotonic 0 0', 'boottime 0 0']}


def plan(mode='AA'):
    value = {'schema': 2, 'mode': mode, 'warmup_seconds': 30, 'measure_seconds': 120,
             'workloads': [{'id': kind, 'kind': kind, 'asset_closure_sha256': HASH,
                            'configuration_sha256': HASH, 'quality': None}
                           for kind in ('scene', 'video', 'web')],
             'artifacts': {'A': {'source_manifest_sha256': HASH, 'engine_sha256': HASH}}}
    if mode == 'AB':
        value['artifacts']['B'] = dict(value['artifacts']['A'])
        for key in ('aa_calibration', 'budgets'):
            value[key] = {'accepted_by': 'root', 'path': 'externally-supplied', 'sha256': HASH}
    value['schedule'] = protocol.schedule(value)
    return value


def owner():
    return {'pid': 10, 'starttime': 123, 'boot_id': 'boot', 'run_id': 'scene-1-1-A',
            'plan_sha256': HASH, 'full_owner_coverage': True,
            'ownership_receipt': {'path': 'ENV-receipt', 'sha256': HASH},
            'cgroups': [{'path': path, 'dev': 1, 'ino': inode, 'dedicated': True,
                        'recursive': True, 'role': role}
                       for path, inode, role in ((SCOPE, 10, 'engine'), (CEF, 20, 'cef'))]}


def process(pid=10, start=123, ticks=100, group=SCOPE, children=()):
    return {'pid': pid, 'starttime': start, 'cpu_ticks': ticks, 'cgroup': group,
            'ppid': 1, 'rss_kib': 2048, 'pss_kib': 1024, 'children': list(children),
            'drm': {'gpu:7': {'drm-engine-render': '100 ns'}}}


def sample(at, cpu, processes=None):
    processes = [process(ticks=cpu // 1000)] if processes is None else processes
    return {'read_begin': at, 'read_end': at + .01,
            'processes': {f'{p["pid"]}:{p["starttime"]}': p for p in processes},
            'cgroups': {path: {'path': path, 'dev': 1, 'ino': inode,
                              'cpu': {'usage_usec': cpu}, 'members': [],
                              'optional': {'memory.current': '4096'}}
                       for path, inode in ((SCOPE, 10), (CEF, 20))}, 'errors': []}


class ClockReadBoundsTests(unittest.TestCase):
    def test_clock_identity_and_collector_use_small_reads_and_keep_boot_guard(self):
        info = mock.Mock(implementation='clock_gettime(CLOCK_MONOTONIC)', monotonic=True, adjustable=False)
        with mock.patch.object(protocol.time, 'get_clock_info', return_value=info), \
                mock.patch.object(protocol, 'Path') as path, \
                mock.patch.object(protocol, 'read_text', side_effect=['boot\n', 'monotonic 0 0\n']) as read:
            path.return_value.stat.return_value = mock.Mock(st_dev=4, st_ino=5)
            domain = protocol.clock_domain()
        self.assertEqual(domain, {**CLOCK_DOMAIN, 'namespace_offsets': ['monotonic 0 0']})
        self.assertEqual(read.call_args_list, [mock.call('/proc/sys/kernel/random/boot_id', 64),
                                              mock.call('/proc/self/timens_offsets', 4096)])
        collector = protocol.Collector(owner())
        with mock.patch.object(protocol, 'read_text', return_value='changed-boot') as read:
            with self.assertRaisesRegex(ValueError, 'boot identity changed'):
                collector.sample()
            read.assert_called_once_with(Path('/proc/sys/kernel/random/boot_id'), 64)


class PlanTests(unittest.TestCase):
    def test_aa_three_same_artifact_repeats_per_workload(self):
        value = protocol.validate_plan(plan())
        self.assertEqual(len(value['schedule']), 9)
        self.assertEqual({row['slot'] for row in value['schedule']}, {'A'})
        self.assertEqual(set(value['artifacts']), {'A'})

    def test_ab_five_predeclared_pairs_not_ten_independent_samples(self):
        value = protocol.validate_plan(plan('AB'), check_evidence=False)
        self.assertEqual(len(value['schedule']), 30)
        scene = value['schedule'][:10]
        self.assertEqual(''.join(r['slot'] for r in scene), 'ABBAABBAAB')
        self.assertEqual([r['pair'] for r in scene], [1, 1, 2, 2, 3, 3, 4, 4, 5, 5])

    def test_changed_schedule_short_window_and_missing_calibration_refused(self):
        value = plan()
        value['schedule'].reverse()
        with self.assertRaises(ValueError):
            protocol.validate_plan(value)
        value = plan()
        value['measure_seconds'] = 119
        with self.assertRaises(ValueError):
            protocol.validate_plan(value)
        value = plan('AB')
        value['aa_calibration']['accepted_by'] = 'inferred-from-filename'
        with self.assertRaises(ValueError):
            protocol.validate_plan(value, check_evidence=False)

    def test_evidence_hash_is_verified(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'receipt.json'
            path.write_text('{}')
            protocol.reference({'path': str(path), 'sha256': protocol.digest(path)})
            with self.assertRaises(ValueError):
                protocol.reference({'path': str(path), 'sha256': HASH})

    def test_duplicate_json_and_nonfinite_constants_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'input.json'
            for text in ('{"a":1,"a":2}', '{"a":NaN}'):
                path.write_text(text)
                with self.assertRaises(ValueError):
                    protocol.load_json(path)


class OwnershipTests(unittest.TestCase):
    @mock.patch.object(protocol, 'reference')
    def test_explicit_dedicated_separate_cef_scope(self, _reference):
        self.assertEqual(protocol.validate_owner(owner())['cgroups'][1]['role'], 'cef')

    @mock.patch.object(protocol, 'reference')
    def test_broad_duplicate_overlapping_and_noncanonical_scopes_refused(self, _reference):
        for replacement in ('/user.slice', SCOPE, SCOPE + '/nested.scope', '/user.slice/../bad.scope'):
            value = owner()
            value['cgroups'][1]['path'] = replacement
            with self.assertRaises(ValueError):
                protocol.validate_owner(value)
        value = owner()
        value['cgroups'][0]['dedicated'] = False
        with self.assertRaises(ValueError):
            protocol.validate_owner(value)

    def test_observer_discovers_grandchild_and_explicit_reparented_cef_member(self):
        value = owner()
        collector = protocol.Collector(value)
        records = {10: process(children=(11,)), 11: process(11, 124, group=SCOPE, children=(12,)),
                   12: process(12, 125), 20: process(20, 126, group=CEF)}
        with mock.patch.object(protocol, 'read_text', return_value='boot'), \
                mock.patch.object(collector, 'process', side_effect=lambda pid: records[pid]), \
                mock.patch.object(collector, 'scope', side_effect=lambda g: {'members': [20] if g['role'] == 'cef' else [10]}):
            result = collector.sample()
        self.assertEqual({p['pid'] for p in result['processes'].values()}, {10, 11, 12, 20})

    def test_root_pid_reuse_is_fatal_and_does_not_adopt_replacement(self):
        collector = protocol.Collector(owner())
        with mock.patch.object(protocol, 'read_text', return_value='boot'), \
                mock.patch.object(collector, 'process', return_value=process(start=999)), \
                mock.patch.object(collector, 'scope', return_value={'members': []}):
            with self.assertRaisesRegex(ValueError, 'identity changed'):
                collector.sample()


class AccountingTests(unittest.TestCase):
    def setUp(self):
        self.samples = [sample(10, 1000000), sample(130, 2000000)]

    def summarize(self):
        return protocol.resource_summary(self.samples, owner(), 100)

    def test_disjoint_cgroups_account_cpu_and_memory_stays_separate(self):
        result = self.summarize()
        self.assertEqual(result['tree_cpu_seconds']['value'], 2)
        self.assertEqual(result['sampled_tree_rss_mib'], [2, 2])
        self.assertIn('memory.current', result['cgroup_charge'][0][SCOPE])
        self.assertEqual(result['gpu_total']['status'], 'UNKNOWN')

    def test_short_lived_child_cpu_survives_in_cgroup_not_process_delta(self):
        self.samples[0]['processes']['22:88'] = process(22, 88, 400, CEF)
        result = self.summarize()
        self.assertEqual(result['tree_cpu_seconds']['value'], 2)
        self.assertTrue(result['observed_process_cpu_seconds']['gaps'])
        self.assertEqual(result['observed_process_cpu_seconds']['value'], 10)

    def test_missing_scope_recreated_scope_and_reset_are_unknown(self):
        for change in ('missing', 'recreated', 'reset'):
            with self.subTest(change=change):
                self.samples = [sample(10, 1000000), sample(130, 2000000)]
                if change == 'missing':
                    del self.samples[-1]['cgroups'][CEF]
                elif change == 'recreated':
                    self.samples[-1]['cgroups'][CEF]['ino'] = 999
                else:
                    self.samples[-1]['cgroups'][CEF]['cpu']['usage_usec'] = 1
                self.assertEqual(self.summarize()['tree_cpu_seconds']['status'], 'UNKNOWN')

    def test_unaccounted_migration_unknown_even_when_scope_cpu_exists(self):
        self.samples[-1]['processes']['10:123']['cgroup'] = '/user.slice/unapproved.scope'
        self.assertEqual(self.summarize()['tree_cpu_seconds']['status'], 'UNKNOWN')

    def test_process_reset_and_missing_endpoint_are_rejected(self):
        self.samples[-1]['processes']['10:123']['cpu_ticks'] = 1
        with self.assertRaisesRegex(ValueError, 'reset'):
            self.summarize()
        with self.assertRaises(ValueError):
            protocol.resource_summary(self.samples[:1], owner(), 100)

    def test_drm_deduplicated_across_processes_with_conflict_marked(self):
        duplicate = process(20, 126, group=CEF)
        self.samples[0]['processes']['20:126'] = duplicate
        self.assertEqual(len(self.summarize()['drm'][0]['clients']), 1)
        duplicate['drm']['gpu:7']['drm-engine-render'] = '110 ns'
        self.assertEqual(self.summarize()['drm'][0]['conflicting_clients'], ['gpu:7'])


class ReportTests(unittest.TestCase):
    def collect_synthetic(self, directory, row_index=0, start=0.0, mode='AA'):
        value = plan(mode)
        if not (directory / 'plan.json').exists():
            protocol.write_json(directory / 'plan.json', value)
        identity = owner()
        row = value['schedule'][row_index]
        identity.update(run_id=row['run_id'], pid=10 + row_index, starttime=123 + row_index)
        owner_path = directory / (row['run_id'] + '-identity.json')
        protocol.write_json(owner_path, identity)
        clock = [start]

        def pause(seconds):
            clock[0] += seconds

        def capture():
            snapshot = sample(clock[0], int(clock[0] * 1000000),
                              [process(identity['pid'], identity['starttime'], int(clock[0] * 1000))])
            # The virtual reader consumes time just like the actual collector.
            # A binary-exact quantum keeps an exactly120s synthetic schedule
            # from becoming119.99999999999999s through decimal float rounding.
            snapshot['read_end'] = clock[0] + 1 / 64
            clock[0] = snapshot['read_end']
            return snapshot

        with mock.patch.object(protocol, 'digest', return_value=HASH), \
                mock.patch.object(protocol, 'reference'), \
                mock.patch.object(protocol, 'clock_domain', return_value=CLOCK_DOMAIN), \
                mock.patch.object(protocol.time, 'monotonic', side_effect=lambda: clock[0]), \
                mock.patch.object(protocol.time, 'sleep', side_effect=pause), \
                mock.patch.object(protocol.Collector, 'sample', side_effect=capture):
            result = protocol.observe(directory / 'plan.json', row['run_id'], owner_path,
                                      directory / row['run_id'])
        return result

    def test_full_synthetic_window_has_real_endpoints_but_no_native_pass(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            result = self.collect_synthetic(directory)
            self.assertEqual(result['resources']['endpoint_span_bounds_seconds'][0], 120)
            self.assertEqual(result['window']['warmup_seconds'], 30)
            self.assertEqual(result['samples_collected'], 121)
            self.assertTrue(all(value['status'] == 'UNKNOWN' for value in result['native_metrics'].values()))
            with mock.patch.object(protocol, 'digest', return_value=HASH), mock.patch.object(protocol, 'reference'):
                summary = protocol.series_report(directory)
            self.assertEqual(summary['collection_status'], 'INCOMPLETE')
            self.assertEqual(summary['CR10'], 'UNKNOWN')

    def test_representably_short_counter_span_still_fails_without_epsilon(self):
        run = {'clock_domain': CLOCK_DOMAIN, 'warmup_started': 0.0,
               'window': {'start_read_begin': 30.0, 'start_read_end': 30.01,
                          'end_read_begin': 150.01, 'end_read_end': 150.02,
                          'warmup_seconds': 30.0}}
        with self.assertRaisesRegex(ValueError, 'counter span shorter'):
            protocol.verify_chronology(run, 'boot')

    def test_long_first_read_cannot_count_as_120s_counter_observation(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            result = self.collect_synthetic(directory)
            child = directory / result['run_id']
            samples = [json.loads(line) for line in (child / 'samples.jsonl').read_text().splitlines()]
            samples[0]['read_end'] = samples[0]['read_begin'] + .9
            result['resources'] = protocol.resource_summary(samples, owner(), result['clk_tck'])
            result['window']['start_read_end'] = samples[0]['read_end']
            (child / 'samples.jsonl').write_text(''.join(json.dumps(s) + '\n' for s in samples))
            (child / 'run.json').write_text(json.dumps(result))
            with mock.patch.object(protocol, 'digest', return_value=HASH), mock.patch.object(protocol, 'reference'):
                with self.assertRaisesRegex(ValueError, 'measurement span'):
                    protocol.series_report(directory)

    def test_actual_reverse_and_overlap_refused_instead_of_sorted_into_schedule(self):
        for mode, first_start, second_start in (('AB', 200.0, 0.0), ('AB', 0.0, 100.0), ('AA', 0.0, 0.0)):
            with self.subTest(mode=mode, starts=(first_start, second_start)), tempfile.TemporaryDirectory() as temp:
                directory = Path(temp)
                self.collect_synthetic(directory, row_index=0, start=first_start, mode=mode)
                self.collect_synthetic(directory, row_index=1, start=second_start, mode=mode)
                with mock.patch.object(protocol, 'digest', return_value=HASH), mock.patch.object(protocol, 'reference'):
                    with self.assertRaisesRegex(ValueError, 'chronology'):
                        protocol.series_report(directory)

    def test_valid_physical_order_accepted_and_clock_namespace_change_refused(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            self.collect_synthetic(directory)
            second = self.collect_synthetic(directory, row_index=1, start=200.0)
            with mock.patch.object(protocol, 'digest', return_value=HASH), mock.patch.object(protocol, 'reference'):
                self.assertEqual(protocol.series_report(directory)['collection_status'], 'INCOMPLETE')
            second['clock_domain'] = {**CLOCK_DOMAIN, 'namespace_ino': 999}
            (directory / second['run_id'] / 'run.json').write_text(json.dumps(second))
            with mock.patch.object(protocol, 'digest', return_value=HASH), mock.patch.object(protocol, 'reference'):
                with self.assertRaisesRegex(ValueError, 'clock domain'):
                    protocol.series_report(directory)

    def test_near_limit_run_receipt_roundtrips_with_explicit_consumer_cap(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            result = self.collect_synthetic(directory)
            # Exercise producer/report agreement above the ordinary plan JSON cap.
            result['diagnostic_padding'] = 'x' * (protocol.MAX_JSON + 1)
            encoded_size = len((json.dumps(result, indent=2) + '\n').encode())
            path = directory / result['run_id'] / 'run.json'
            with mock.patch.object(protocol, 'MAX_RUN', encoded_size), \
                    mock.patch.object(protocol, 'digest', return_value=HASH), \
                    mock.patch.object(protocol, 'reference'):
                protocol.write_run(path, result)
                self.assertEqual(protocol.series_report(directory)['collection_status'], 'INCOMPLETE')
            with self.assertRaisesRegex(ValueError, 'exceeds'):
                protocol.load_json(path)
            with self.assertRaisesRegex(ValueError, 'exceeds'):
                protocol.load_json(path, encoded_size - 1)

    def test_oversize_derived_summary_fails_and_preserves_raw_artifact(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            result = self.collect_synthetic(directory)
            child = directory / result['run_id']
            raw = (child / 'samples.jsonl').read_bytes()
            result['resources']['oversize_control'] = 'x' * 200000
            path = child / 'run.json'
            with mock.patch.object(protocol, 'MAX_RUN', 10000):
                with self.assertRaisesRegex(ValueError, 'raw samples retained'):
                    protocol.write_run(path, result)
            failure = protocol.load_json(path)
            self.assertEqual(failure['status'], 'failed')
            self.assertEqual(failure['resources']['status'], 'UNKNOWN')
            self.assertEqual((child / 'samples.jsonl').read_bytes(), raw)

    def test_shortened_window_not_salvaged_as_completed_sample(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            result = self.collect_synthetic(directory)
            run_path = directory / result['run_id'] / 'run.json'
            result['window']['warmup_seconds'] = 29
            run_path.write_text(json.dumps(result))
            with mock.patch.object(protocol, 'digest', return_value=HASH), mock.patch.object(protocol, 'reference'):
                with self.assertRaisesRegex(ValueError, 'endpoint'):
                    protocol.series_report(directory)

    def test_observation_failure_persists_failed_run_without_touching_engine(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            protocol.write_json(directory / 'plan.json', plan())
            protocol.write_json(directory / 'identity.json', owner())
            child = directory / 'failed'
            with mock.patch.object(protocol, 'digest', return_value=HASH), \
                    mock.patch.object(protocol, 'reference'), \
                    mock.patch.object(protocol.Collector, 'sample', side_effect=ValueError('pinned PID mismatch')):
                with self.assertRaisesRegex(ValueError, 'pinned PID'):
                    protocol.observe(directory / 'plan.json', 'scene-1-1-A', directory / 'identity.json', child)
            result = protocol.load_json(child / 'run.json')
            self.assertEqual(result['status'], 'failed')
            self.assertIn('pinned PID mismatch', result['failure'])
            self.assertEqual(result['samples_collected'], 0)

    def test_missing_and_failed_runs_retained_and_native_unknown(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            value = plan()
            protocol.write_json(directory / 'plan.json', value)
            row = value['schedule'][0]
            child = directory / row['run_id']
            child.mkdir()
            protocol.write_json(child / 'run.json', {**row, 'schema': 2, 'status': 'failed',
                'plan_sha256': protocol.digest(directory / 'plan.json'), 'failure': 'explicit controlled failure'})
            result = protocol.series_report(directory)
            self.assertEqual(len(result['runs']), 9)
            self.assertEqual(result['runs'][0]['status'], 'failed')
            self.assertEqual(result['runs'][1]['status'], 'NOT_RUN')
            self.assertEqual(result['collection_status'], 'INCOMPLETE')
            self.assertEqual(result['CR10'], 'UNKNOWN')
            self.assertFalse(result['native_metrics_present'])
            self.assertFalse(result['quality_evidence_present'])

    def test_wrong_plan_run_is_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            value = plan()
            protocol.write_json(directory / 'plan.json', value)
            row = value['schedule'][0]
            child = directory / row['run_id']
            child.mkdir()
            protocol.write_json(child / 'run.json', {**row, 'status': 'failed', 'plan_sha256': HASH})
            with self.assertRaisesRegex(ValueError, 'provenance'):
                protocol.series_report(directory)


if __name__ == '__main__':
    unittest.main()
