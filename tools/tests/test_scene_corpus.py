import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parents[1]))
import local_corpus as corpus
import scene_corpus as runner


class SceneCorpusTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.shared = self.root / 'shared'
        self.shared.mkdir()
        self.limits = dict(timeout=10, max_bytes=100000, depth=4, files=100, metadata_bytes=8192, json_depth=16)
        self.entries = []
        for ident in ('a', 'b'):
            path = self.root / ident
            path.mkdir()
            (path / 'project.json').write_text(json.dumps({'type': 'scene', 'file': 'scene.json'}))
            content = corpus.Scanner(self.limits).tree(path)
            self.entries.append(dict(case_id=ident, private_path=str(path), classification='scene', content=content))
        self.data = dict(limits=self.limits, source_snapshot={'sha256': 'fixture'}, entries=self.entries,
                         shared_assets={'private_path': str(self.shared), 'content': corpus.Scanner(self.limits).tree(self.shared)})
        self.output = self.root / 'output'
        self.output.mkdir()
        self.proof = {'binary_sha256': 'fixture'}

    def probe(self, callback=None, exit_override=None, binary=Path('/typed-example'), **options):
        def child(argv, directory, timeout):
            record = {'schema_version': 1, 'status': 'LOAD_SUPPORTED'}
            if argv[-2].endswith('/b'):
                record.update(status='UNSUPPORTED', reason='fixture refusal')
            (directory / 'stdout.log').write_text(json.dumps(record))
            (directory / 'stderr.log').write_bytes(b'')
            if callback:
                callback(argv)
            code = 0 if record['status'] == 'LOAD_SUPPORTED' else 1
            return dict(process_status='EXITED', exit_code=code if exit_override is None else exit_override, direct_child_reaped=True)
        with patch.object(runner, 'provenance', return_value=self.proof), patch.object(runner, 'run_case', side_effect=child) as child_mock:
            report = runner.probe(self.data, binary, 'fixture', None, self.output, **options)
        return report, child_mock

    def worker_options(self):
        return dict(shader_worker='/proc/123/fd/8', shader_worker_sha256='a' * 64,
                    shader_worker_receipt=self.root / 'worker-receipt.json', case_timeout=31)

    def test_worker_exact_argv_and_host_reported_cleanup(self):
        with patch.object(runner, 'WorkerGuard') as guard:
            guard.return_value.initial = {'fixture': 'binding'}
            guard.return_value.binding.return_value = {'fixture': 'binding'}
            report, child = self.probe(binary=Path('/typed example with spaces'), **self.worker_options())
        argv = child.call_args_list[0].args[0]
        self.assertEqual(argv, ['/typed example with spaces', '--json', '--shader-worker', '/proc/123/fd/8',
                                str(self.root / 'a'), str(self.shared)])
        self.assertTrue(report['summary']['evidence_complete'])
        self.assertTrue(all(e['worker_cleanup'] == 'HOST_REPORTED_CONFIRMED' for e in report['entries']))
        guard.return_value.close.assert_called_once()

    def test_worker_partial_options_and_short_budget_refused_before_spawn(self):
        with patch.object(runner, 'run_case') as spawn:
            for options in (dict(shader_worker='/proc/123/fd/8'),
                            dict(self.worker_options(), case_timeout=10),
                            dict(self.worker_options(), timeout=30),
                            dict(self.worker_options(), timeout=86401),
                            dict(self.worker_options(), case_timeout=301)):
                with self.assertRaises(corpus.InventoryError):
                    runner.probe(self.data, Path('/typed-example'), 'fixture', None, self.output, **options)
        spawn.assert_not_called()

    def test_worker_never_starts_with_less_than_31s_remaining(self):
        with patch.object(runner.time, 'monotonic', return_value=0) as clock, patch.object(runner, 'WorkerGuard') as guard:
            def binding():
                clock.return_value = 272
                return {'fixture': 'binding'}
            guard.return_value.binding.side_effect = binding
            report, child = self.probe(**self.worker_options())
        child.assert_not_called()
        self.assertTrue(all(e['reason'] == 'insufficient_worker_case_budget' for e in report['entries']))
        self.assertFalse(report['summary']['evidence_complete'])

    def test_worker_provenance_failure_prevents_spawn(self):
        with patch.object(runner, 'provenance', side_effect=[self.proof, corpus.InventoryError('worker source mismatch')]), patch.object(runner, 'WorkerGuard') as guard, patch.object(runner, 'run_case') as spawn:
            report = runner.probe(self.data, Path('/typed-example'), 'fixture', None, self.output, **self.worker_options())
        spawn.assert_not_called()
        guard.return_value.close.assert_called_once()
        self.assertFalse(report['summary']['evidence_complete'])
        self.assertEqual(len(report['entries']), 2)

    def test_combined_worker_receipt_requires_exact_argv_log_and_sources(self):
        receipt = self.root / 'receipt.json'
        log = b'accepted combined build'
        (self.root / 'command.log').write_bytes(log)
        proof = dict(status='pass', exit_code=0, argv=runner.WORKER_BUILD_ARGV,
                     cleanup_complete=True, changed_sources=[], source_manifest={'fixture': 'hash'},
                     log_sha256=corpus.sha(log), log_bytes=len(log))
        guard = unittest.mock.Mock()
        guard.binding.return_value = {'sha256': 'a' * 64}
        with patch.object(runner, 'relevant_sources', return_value={'fixture': 'hash'}):
            receipt.write_text(json.dumps(proof))
            accepted = runner.provenance('/proc/123/fd/8', 'a' * 64, receipt, guard)
            self.assertEqual(accepted['build_argv'], runner.WORKER_BUILD_ARGV)
            for field, value in (('argv', runner.BUILD_ARGV), ('source_manifest', {'fixture': 'wrong'}),
                                 ('log_sha256', 'wrong'), ('cleanup_complete', False)):
                wrong = dict(proof, **{field: value})
                receipt.write_text(json.dumps(wrong))
                with self.assertRaises(corpus.InventoryError):
                    runner.provenance('/proc/123/fd/8', 'a' * 64, receipt, guard)
            receipt.write_text(json.dumps(proof))
            with self.assertRaises(corpus.InventoryError):
                runner.provenance('/proc/123/fd/8', 'b' * 64, receipt, guard)

    def test_worker_binding_change_invalidates_all_and_stops_spawn(self):
        with patch.object(runner, 'WorkerGuard') as guard:
            guard.return_value.initial = {'fixture': 'binding'}
            guard.return_value.binding.side_effect = [{'fixture': 'binding'}, corpus.InventoryError('worker_capability_binding_changed')]
            report, child = self.probe(**self.worker_options())
        self.assertEqual(child.call_count, 1)
        self.assertTrue(all(e['load_status'] == 'UNKNOWN' for e in report['entries']))
        self.assertIn('worker_capability_binding_changed', report['errors'])
        self.assertTrue(report['worker_provenance_uncertainty'])
        self.assertEqual(report['entries'][0]['worker_cleanup'], 'UNCONFIRMED')

    def test_worker_uncertainty_aborts_remaining_cases(self):
        for status, record in (('TIMEOUT', None), ('CANCELLED', None),
                               ('EXITED', {'schema_version': 1, 'status': 'ERROR', 'kind': 'cleanup_unconfirmed'})):
            directory = self.root / ('worker-' + status + ('-typed' if record else ''))
            directory.mkdir()
            def child(argv, output, timeout):
                (output / 'stdout.log').write_text(json.dumps(record))
                (output / 'stderr.log').write_bytes(b'')
                return dict(process_status=status, exit_code=1, direct_child_reaped=True)
            with patch.object(runner, 'provenance', return_value=self.proof), patch.object(runner, 'WorkerGuard'), patch.object(runner, 'run_case', side_effect=child) as spawn:
                report = runner.probe(self.data, Path('/typed-example'), 'fixture', None, directory, **self.worker_options())
            self.assertEqual(spawn.call_count, 1)
            self.assertEqual(report['entries'][0]['worker_cleanup'], 'UNCONFIRMED')
            self.assertEqual(report['entries'][1]['reason'], 'prior_worker_cleanup_unconfirmed')
            self.assertTrue(all(e['load_status'] == 'UNKNOWN' for e in report['entries']))

    def test_worker_guard_pins_exact_procfd_and_detects_in_place_change(self):
        binary = self.root / 'worker with spaces'
        binary.write_bytes(b'\x7fELFfixture')
        binary.chmod(0o700)
        with binary.open('rb') as external:
            exact = f'/proc/{os.getpid()}/fd/{external.fileno()}'
            guard = runner.WorkerGuard(exact, corpus.sha(binary.read_bytes()))
            try:
                self.assertEqual(guard.path, exact)
                before = guard.binding()
                self.assertEqual(before, guard.initial)
                binary.write_bytes(b'\x7fELFchanged')
                with self.assertRaises(corpus.InventoryError):
                    guard.binding()
            finally:
                guard.close()
        with self.assertRaises(corpus.InventoryError):
            runner.WorkerGuard(str(binary), corpus.sha(binary.read_bytes()))
        with binary.open('rb') as external:
            with self.assertRaises(corpus.InventoryError):
                runner.WorkerGuard(f'/proc/{os.getpid()}/fd/{external.fileno()}', '0' * 64)

    def test_typed_load_refusal_and_denominator_without_rendering(self):
        self.data['entries'].append(dict(case_id='video', classification='video'))
        report, child = self.probe()
        self.assertEqual(child.call_count, 2)
        self.assertEqual(report['summary']['load_statuses'], {'LOAD_SUPPORTED': 1, 'UNSUPPORTED': 1})
        self.assertTrue(report['summary']['evidence_complete'])
        self.assertTrue(all(e['runtime_status'] == 'NOT_RUN' and e['rendering'] == 'UNKNOWN' for e in report['entries']))

    def test_stale_project_stays_unknown_without_spawn(self):
        (self.root / 'a/new').write_bytes(b'changed')
        report, child = self.probe()
        self.assertEqual(child.call_count, 1)
        self.assertEqual(report['entries'][0]['load_status'], 'UNKNOWN')
        self.assertEqual(len(report['entries']), 2)
        self.assertFalse(report['summary']['evidence_complete'])

    def test_stale_shared_prevents_all_probes(self):
        (self.shared / 'new').write_bytes(b'changed')
        report, child = self.probe()
        child.assert_not_called()
        self.assertTrue(all(e['load_status'] == 'UNKNOWN' for e in report['entries']))

    def test_post_project_change_invalidates_only_affected_case(self):
        def change(argv):
            if argv[2].endswith('/a'):
                (self.root / 'a/new').write_bytes(b'changed')
        report, _ = self.probe(change)
        self.assertEqual(report['entries'][0]['load_status'], 'UNKNOWN')
        self.assertEqual(report['entries'][1]['load_status'], 'UNSUPPORTED')

    def test_post_shared_change_invalidates_all_cases(self):
        report, _ = self.probe(lambda argv: (self.shared / 'new').write_bytes(b'changed'))
        self.assertTrue(all(e['load_status'] == 'UNKNOWN' for e in report['entries']))
        self.assertIn('shared_inputs_changed_during_probe', report['errors'])

    def test_nonobject_example_json_keeps_denominator_and_continues(self):
        def change(argv):
            if argv[2].endswith('/a'):
                (self.output / 'a/stdout.log').write_text('[]')
        report, child = self.probe(change)
        self.assertEqual(child.call_count, 2)
        self.assertEqual(report['entries'][0]['load_status'], 'UNKNOWN')
        self.assertEqual(report['entries'][0]['reason'], 'example_json_not_object')
        self.assertEqual(report['entries'][1]['load_status'], 'UNSUPPORTED')

    def test_signal_and_panic_exit_never_accept_valid_json(self):
        for code in (-9, 101, 2):
            with self.subTest(code=code):
                self.output = self.root / ('output-' + str(code))
                self.output.mkdir()
                report, _ = self.probe(exit_override=code)
                self.assertTrue(all(e['load_status'] == 'UNKNOWN' for e in report['entries']))
                self.assertFalse(report['summary']['evidence_complete'])

    def test_empty_and_unexpected_selector_never_probe(self):
        with patch.object(runner, 'provenance', return_value=self.proof) as proof, patch.object(runner, 'run_case') as child:
            report = runner.probe(self.data, Path('/fixture'), 'fixture', None, self.output, expected_scene_count=70)
            self.assertFalse(report['summary']['evidence_complete'])
            self.assertEqual(report['errors'], ['empty_or_unexpected_scene_selector'])
            self.data['entries'] = []
            report = runner.probe(self.data, Path('/fixture'), 'fixture', None, self.output)
            self.assertFalse(report['summary']['evidence_complete'])
            self.assertEqual(report['errors'], ['empty_or_unexpected_scene_selector'])
            proof.assert_not_called()
            child.assert_not_called()

    def test_binary_or_source_provenance_failure_never_spawns(self):
        with patch.object(runner, 'provenance', side_effect=corpus.InventoryError('fixture source mismatch')), patch.object(runner, 'run_case') as spawn:
            report = runner.probe(self.data, Path('/typed-example'), 'fixture', None, self.output)
        spawn.assert_not_called()
        self.assertEqual(report['summary']['scene_entries'], 2)
        self.assertFalse(report['summary']['evidence_complete'])

    def test_cancel_and_timeout_are_not_complete(self):
        with patch.object(corpus, 'CANCELLED', True):
            report, child = self.probe()
        child.assert_not_called()
        self.assertFalse(report['summary']['evidence_complete'])
        for value in (0, -1, float('nan'), float('inf')):
            with self.assertRaises(corpus.InventoryError):
                runner.probe(self.data, Path('/fixture'), 'fixture', None, self.output, timeout=value)

    def test_owned_group_retirement_precedes_reaping(self):
        result = runner.run_case(['/usr/bin/python3', '-c', 'print("fixture")'], self.output, 1)
        self.assertEqual(result['exit_code'], 0)
        self.assertTrue(result['direct_child_reaped'])

    def test_child_output_cannot_exceed_stream_limit(self):
        result = runner.run_case(['/usr/bin/python3', '-c', 'import os; os.write(1, b"x" * (2 * 1024 ** 2))'], self.output, 1)
        self.assertLessEqual((self.output / 'stdout.log').stat().st_size, 1024 ** 2)
        self.assertTrue(result['direct_child_reaped'])
        other = self.root / 'timeout'
        other.mkdir()
        result = runner.run_case(['/usr/bin/python3', '-c', 'import time; time.sleep(5)'], other, 0.05)
        self.assertEqual(result['process_status'], 'TIMEOUT')
        self.assertTrue(result['direct_child_reaped'])

    def test_provenance_rejects_wrong_receipt_and_binary(self):
        receipt = self.root / 'receipt.json'
        receipt.write_text(json.dumps({'status': 'pass', 'argv': ['wallarium']}))
        with self.assertRaises(corpus.InventoryError):
            runner.provenance(Path('/never-open'), 'bad', receipt)
        (self.root / 'command.log').write_bytes(b'fixture build log')
        proof = {'status': 'pass', 'exit_code': 0, 'argv': runner.BUILD_ARGV, 'cleanup_complete': True,
                 'changed_sources': [], 'source_manifest': {'fixture': {'sha256': 'hash'}},
                 'log_sha256': corpus.sha(b'fixture build log'), 'log_bytes': len(b'fixture build log')}
        receipt.write_text(json.dumps(proof))
        binary = self.root / 'binary'
        binary.write_bytes(b'not accepted')
        with patch.object(runner, 'relevant_sources', return_value={'fixture': 'hash'}):
            with self.assertRaises(corpus.InventoryError):
                runner.provenance(binary, 'bad', receipt)
            accepted = runner.provenance(binary, corpus.sha(b'not accepted'), receipt)
            self.assertEqual(accepted['binary_sha256'], corpus.sha(b'not accepted'))
            for field, value in (('cleanup_complete', 'truthy'), ('changed_sources', None)):
                old = proof[field]
                proof[field] = value
                receipt.write_text(json.dumps(proof))
                with self.assertRaisesRegex(corpus.InventoryError, 'unaccepted_example_build_receipt'):
                    runner.provenance(binary, corpus.sha(b'not accepted'), receipt)
                proof[field] = old
            proof['exit_code'] = 1
            receipt.write_text(json.dumps(proof))
            with self.assertRaisesRegex(corpus.InventoryError, 'unaccepted_example_build_receipt'):
                runner.provenance(binary, corpus.sha(b'not accepted'), receipt)
            proof['exit_code'] = 0
            receipt.write_text(json.dumps(proof))
            (self.root / 'command.log').write_bytes(b'changed log')
            with self.assertRaisesRegex(corpus.InventoryError, 'build_log_integrity_mismatch'):
                runner.provenance(binary, corpus.sha(b'not accepted'), receipt)


class ImmutableExampleTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        binary = os.environ.get('WLR_SCENE_INSPECT_BINARY')
        expected = os.environ.get('WLR_SCENE_INSPECT_SHA256')
        if not binary or not expected:
            raise unittest.SkipTest('Set immutable helper path and SHA after coordinated example build; no auto-build.')
        cls.binary = Path(binary).resolve(strict=True)
        if corpus.sha(corpus.bounded_read(cls.binary, 512 * 1024 ** 2)) != expected:
            raise AssertionError('Immutable example SHA mismatch')

    def execute(self, args):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            result = runner.run_case([str(self.binary), *map(str, args)], directory, 10)
            return result, (directory / 'stdout.log').read_text(), (directory / 'stderr.log').read_text()

    def test_positive_json_and_preserved_human_output(self):
        project = runner.ROOT / 'fixtures/scenes/layered-anchors'
        result, output, error = self.execute(['--json', project])
        self.assertEqual(result['exit_code'], 0, error)
        record = json.loads(output)
        self.assertEqual((record['status'], record['width'], record['height'], record['images']),
                         ('LOAD_SUPPORTED', 8, 8, 5))
        result, output, error = self.execute([project])
        self.assertEqual(result['exit_code'], 0, error)
        self.assertTrue(output.startswith('scene=8x8 images=5 particles=0\n'))

    def test_application_poison_and_video_refused_before_assets(self):
        with tempfile.TemporaryDirectory() as temporary:
            video = Path(temporary)
            (video / 'project.json').write_text(json.dumps({'type': 'video', 'file': 'missing.mp4'}))
            (video / 'scene.pkg').write_bytes(b'poison package')
            for project in (runner.ROOT / 'fixtures/application/poison-package', video):
                result, output, error = self.execute(['--json', project, video / 'missing-shared-assets'])
                self.assertEqual(result['exit_code'], 1, error)
                record = json.loads(output)
                self.assertEqual((record['status'], record['kind'], record['asset']),
                                 ('UNSUPPORTED', 'unsupported', 'project.json'))


if __name__ == '__main__':
    unittest.main()
