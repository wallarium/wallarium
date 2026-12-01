"""Recovery tests use only owned Python children; no real desktop mutations."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import desktop_trial as trial
import performance


class TaskCpuSampleTests(unittest.TestCase):
    @staticmethod
    def task(directory, tid, start, user, system, comm='mirror-out-0'):
        path = directory / 'task' / str(tid)
        path.mkdir(parents=True, exist_ok=True)
        fields = ['S'] + ['0'] * 40
        fields[11], fields[12], fields[19] = str(user), str(system), str(start)
        (path / 'stat').write_text(f'{tid} ({comm}) ' + ' '.join(fields))

    def test_task_identity_preserves_reuse_and_names_with_parentheses(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            self.task(directory, 12, 100, 3, 4, 'driver (queue)')
            first = performance.task_cpu_sample(directory)
            self.task(directory, 12, 200, 1, 0, 'mirror-wsi-0')
            second = performance.task_cpu_sample(directory)
        self.assertEqual(first['status'], 'BOUNDED_ENDPOINT_SNAPSHOT')
        self.assertEqual(first['tasks'][0], {'tid': 12, 'starttime': 100,
                         'comm': 'driver (queue)', 'cpu_ticks': 7, 'state': 'S'})
        self.assertNotEqual(first['tasks'][0]['starttime'], second['tasks'][0]['starttime'])
        self.assertEqual(second['tasks'][0]['cpu_ticks'], 1)

    def test_task_cpu_deltas_reject_tid_reuse_and_do_not_claim_process_coverage(self):
        def sample(at, start, ticks):
            return {'monotonic': at, 'processes': {'10': {
                'identity': {'pid': 10, 'starttime': 90},
                'task_cpu': {'status': 'BOUNDED_ENDPOINT_SNAPSHOT', 'tasks': [
                    {'tid': 10, 'starttime': 90, 'cpu_ticks': ticks, 'comm': 'engine', 'role': 'shared-source-group'},
                    {'tid': 12, 'starttime': start, 'cpu_ticks': ticks, 'comm': 'driver', 'role': 'engine-thread-unclassified'}]}}}}
        with mock.patch.object(performance.os, 'sysconf', return_value=100):
            result = performance.task_cpu_summary([sample(5, 1, 100), sample(17, 2, 124)])
        self.assertEqual(len(result['matched_tasks']), 1)
        self.assertEqual(result['role_cpu_percent'], {'shared-source-group': 2.0})
        self.assertEqual(result['first_only_task_lifetimes'], [[10, 90, 12, 1]])
        self.assertEqual(result['last_only_task_lifetimes'], [[10, 90, 12, 2]])
        self.assertEqual(result['status'], 'MATCHED_ENDPOINT_TASKS_ONLY')

    def test_bounded_task_overflow_and_missing_reads_are_explicit(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            self.task(directory, 12, 100, 3, 4)
            self.task(directory, 13, 101, 4, 5)
            with mock.patch.object(performance, 'MAX_TASK_SAMPLES', 1):
                bounded = performance.task_cpu_sample(directory)
            with mock.patch.object(trial, 'bounded_read', side_effect=FileNotFoundError):
                vanished = performance.task_cpu_sample(directory)
        self.assertEqual(bounded['status'], 'UNKNOWN')
        self.assertTrue(bounded['overflow'])
        self.assertEqual(len(bounded['tasks']), 1)
        self.assertEqual(vanished['status'], 'UNKNOWN')
        self.assertEqual(vanished['vanished_during_read'], 2)
        self.assertEqual(vanished['tasks'], [])


@unittest.skipUnless(hasattr(os, 'pidfd_open') and hasattr(__import__('signal'), 'pidfd_send_signal'),
                     'requires system Python pidfd APIs')
class RecoveryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        self.path = self.directory / 'state.json'
        self.original = subprocess.Popen([sys.executable, '-c', 'import time;time.sleep(120)', str(time.time_ns())])
        self.addCleanup(self.cleanup)
        # fork/exec can expose an empty cmdline temporarily; wait for exact argv readiness.
        deadline = time.monotonic() + 2
        while True:
            try:
                saved = trial.snapshot(self.original.pid)
                if saved['argv'] == self.original.args:
                    break
            except (OSError, trial.TrialError):
                pass
            if time.monotonic() > deadline:
                self.fail('fixture never reached exec readiness')
            time.sleep(0.005)
        saved.update(output='fixture', executable_identity=trial.file_identity(saved['exe']))
        self.saved = saved
        command = [sys.executable, '-c', 'import time;time.sleep(120)', 'benchmark-fixture']
        self.state = {'fixture': True, 'state_path': str(self.path), 'originals': [saved],
                      'unchanged': [], 'restore_needed': [], 'restored': [], 'restore_errors': [],
                      'runs': [], 'sequence': 'AB', 'binaries': {},
                      'commands': {'A': command, 'B': command},
                      'executables': {'A': sys.executable, 'B': sys.executable},
                      'cwds': {'A': str(self.directory), 'B': str(self.directory)},
                      'envs': {'A': dict(os.environ), 'B': dict(os.environ)},
                      'startup': 0.05, 'warmup': 0.05, 'measure': 0.1, 'sample_intervals': 2,
                      'deadline_seconds': 4, 'screenshots': False}

    def cleanup(self):
        trial.stop_owned([self.original])
        if self.path.exists():
            state = json.loads(self.path.read_text())
            for record in state.get('restored', []):
                try:
                    current = trial.snapshot(record['pid'])
                    if trial.same_command(self.saved, current):
                        trial.stop_exact(current)
                except (OSError, trial.TrialError):
                    pass

    def launch(self):
        trial.save_state(self.path, self.state)
        read_fd, write_fd = os.pipe()
        child = subprocess.Popen([sys.executable, str(Path(performance.__file__)), '--worker', str(self.path),
                                  '--control-fd', str(read_fd)], pass_fds=(read_fd,),
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        os.close(read_fd)
        def finish():
            try:
                os.close(write_fd)
            except OSError:
                pass
            child.communicate(timeout=8)
        self.addCleanup(finish)
        return child, write_fd

    def assert_restore(self, child, code):
        stdout, stderr = child.communicate(timeout=8)
        self.assertEqual(child.returncode, code, stdout + stderr)
        state = json.loads(self.path.read_text())
        self.assertEqual(state['restore_errors'], [])
        self.assertEqual(state['cleanup_errors'], [])
        self.assertTrue(trial.same_command(self.saved, trial.snapshot(state['restored'][0]['pid'])))
        for run in state['runs']:
            with self.assertRaises(OSError):
                trial.snapshot(run['pid'])
        return state

    def test_all_runs_stop_owned_children_and_restore(self):
        child, _ = self.launch()
        state = self.assert_restore(child, 0)
        self.assertEqual(len(state['runs']), 2)
        self.assertEqual(state['phase'], 'completed; restored')

    def test_parent_eof_stops_hanging_engine_and_restores(self):
        self.state['warmup'] = 100
        child, writer = self.launch()
        deadline = time.monotonic() + 3
        while not json.loads(self.path.read_text()).get('runs'):
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.01)
        os.close(writer)
        state = self.assert_restore(child, 1)
        self.assertIn('parent pipe closed', state['failure'])

    def test_deadline_stops_hanging_engine_and_restores(self):
        self.state.update(deadline_seconds=0.2, warmup=100)
        child, _ = self.launch()
        self.assertIn('deadline', self.assert_restore(child, 1)['failure'])

    def test_early_failure_restores(self):
        self.state['commands']['A'] = [sys.executable, '-c', 'raise SystemExit(7)']
        child, _ = self.launch()
        self.assertIn('exited early', self.assert_restore(child, 1)['failure'])

    def test_failure_between_runs_restores(self):
        self.state['executables']['B'] = '/nonexistent/fixture-only'
        child, _ = self.launch()
        state = self.assert_restore(child, 1)
        self.assertEqual(len(state['runs']), 1)
        self.assertIn('No such file', state['failure'])

    def test_cleanup_exception_does_not_skip_exact_restore(self):
        self.state['sequence'] = ''
        trial.save_state(self.path, self.state)
        reader, writer = os.pipe()
        retained = []
        real_popen = subprocess.Popen
        self.addCleanup(trial.stop_owned, retained)
        def retain(*args, **kwargs):
            child = real_popen(*args, **kwargs)
            retained.append(child)
            return child
        try:
            with mock.patch.object(performance.trial, 'stop_owned', side_effect=RuntimeError('fixture cleanup')), \
                 mock.patch.object(performance.trial.subprocess, 'Popen', side_effect=retain):
                result = performance.worker(self.path, reader)
        finally:
            os.close(writer)
        state = json.loads(self.path.read_text())
        self.assertEqual(result, 1)
        self.assertEqual(state['phase'], 'failed; restored')
        self.assertTrue(state['cleanup_errors'])
        self.assertTrue(trial.same_command(self.saved, trial.snapshot(state['restored'][0]['pid'])))

    def test_changed_original_refuses_before_signaling(self):
        self.state['originals'][0]['executable_identity'] = []
        child, _ = self.launch()
        child.communicate(timeout=8)
        self.assertEqual(child.returncode, 1)
        state = json.loads(self.path.read_text())
        self.assertEqual(state['restore_needed'], [])
        self.assertIsNone(self.original.poll())




class TelemetryTests(unittest.TestCase):
    def test_duplicate_drm_fds_count_each_client_once(self):
        first = 'drm-pdev: 0000:00:02.0\ndrm-client-id: 526\ndrm-engine-render: 123 ns\n'
        second = 'drm-pdev: 0000:00:02.0\ndrm-client-id: 527\ndrm-engine-render: 456 ns\n'
        clients = performance.drm_clients([first] * 4 + [second, 'pos: 0\n'])
        self.assertEqual(len(clients), 2)
        self.assertEqual(sum(int(v['drm-engine-render'].split()[0]) for v in clients.values()), 579)


class SummaryTests(unittest.TestCase):
    def setUp(self):
        import performance_report
        self.report = performance_report
        self.samples = [{'monotonic': t, 'cpu_ticks': c, 'starttime': 42, 'rss_kib': 2048,
                         'pss_kib': 1024, 'children': [],
                         'drm': {'gpu:7': {'drm-engine-render': f'{g} ns',
                                          'drm-resident-system0': '2 MiB', 'drm-total-system0': '4096 KiB'}}}
                        for t, c, g in [(10, 100, 0), (11, 150, 100000000), (12, 200, 200000000)]]

    def test_cpu_uses_core_percent_and_gpu_delta(self):
        result = self.report.summarize(self.samples, 100)
        self.assertEqual(result['cpu_percent'], 50)
        self.assertEqual(result['gpu']['engine_busy_percent']['drm-engine-render'], 10)
        self.assertEqual(result['rss_mib']['median'], 2)
        self.assertEqual(result['gpu']['allocated_mib']['median'], 4)

    def test_unitless_zero_drm_memory_is_valid(self):
        self.samples[0]['drm']['gpu:7']['drm-resident-stolen-local0'] = '0'
        self.assertNotIn('unavailable', self.report.gpu_summary(self.samples))

    def test_client_change_is_unavailable(self):
        self.samples[-1]['drm'] = {'new:8': self.samples[-1]['drm']['gpu:7']}
        self.assertIn('unavailable', self.report.gpu_summary(self.samples))

    def test_gpu_counter_reset_is_unavailable(self):
        self.samples[-1]['drm']['gpu:7']['drm-engine-render'] = '3 ns'
        self.assertIn('reset', self.report.gpu_summary(self.samples)['unavailable'])

    def test_cpu_reset_is_rejected(self):
        self.samples[-1]['cpu_ticks'] = 0
        with self.assertRaises(ValueError):
            self.report.summarize(self.samples, 100)

    def test_aggregate_weights_runs_equally_and_reports_ratio_of_medians(self):
        row = self.report.summarize(self.samples, 100)
        runs = [{**row, 'engine': engine, 'cpu_percent': value}
                for engine, value in [('A', 1), ('A', 2), ('A', 99), ('B', 4), ('B', 4), ('B', 5)]]
        result = self.report.aggregate(runs)
        self.assertEqual(result['A']['cpu_percent']['median'], 2)
        self.assertEqual(result['A']['cpu_percent']['max'], 99)
        self.assertEqual(result['median_ratio_A_over_B']['cpu_percent'], 0.5)

    def test_process_reuse_is_rejected(self):
        self.samples[-1]['starttime'] = 43
        with self.assertRaises(ValueError):
            self.report.summarize(self.samples, 100)


if __name__ == '__main__':
    unittest.main()
