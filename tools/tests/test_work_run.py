"""Disposable-process checks: no native toolchain, GPU or desktop access."""
import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

RUNNER = Path(__file__).resolve().parents[1] / 'work_run.py'


@unittest.skipUnless(hasattr(os, 'pidfd_open') and hasattr(signal, 'pidfd_send_signal'), 'Linux pidfd Python required')
class RunnerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / 'tools').mkdir()
        (self.root / 'tools/work_run.py').write_bytes(RUNNER.read_bytes())

    def start(self, code=None, command=None, kind='cpu'):
        return subprocess.Popen([sys.executable, str(self.root / 'tools/work_run.py'), '--grace', '.15', kind, '--',
                                 *(command if command is not None else [sys.executable, '-c', code])],
                                cwd=self.root, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def receipt(self, process):
        path = Path(process.stdout.readline().strip())
        self.assertTrue(path.is_file())
        return path

    def finish(self, process, path):
        out, err = process.communicate(timeout=12)
        self.assertFalse(err, err)
        data = json.loads(path.read_text())
        self.assertFalse(path.with_suffix('.tmp').exists())
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        return data

    def test_success_failure_spawn_and_log(self):
        for command, expected in (([sys.executable, '-c', 'print("complete"); import sys; sys.exit(0)'], 'pass'),
                                  ([sys.executable, '-c', 'raise SystemExit(7)'], 'command_failed'),
                                  (['/does-not-exist-env01'], 'spawn_or_supervision_error'),
                                  ([sys.executable, '-c', 'import os,signal; os.kill(os.getpid(), signal.SIGTERM)'], 'command_signal')):
            p = self.start(command=command)
            path = self.receipt(p)
            data = self.finish(p, path)
            self.assertEqual(data['status'], expected)
            self.assertEqual(p.returncode == 0, expected == 'pass')
            self.assertTrue((path.parent / 'command.log').is_file())
            if expected == 'pass':
                self.assertEqual((path.parent / 'command.log').read_text(), 'complete\n')
                self.assertEqual(data['cargo_build_jobs'], 4)

    def test_cooperative_lock_covers_detached_descendant_cleanup(self):
        marker = self.root / 'child-ready'
        # Parent succeeds while an adopted setsid grandchild ignores TERM.
        code = ('import os,signal,time; p=os.fork(); '
                '\nif p==0:\n os.setsid(); signal.signal(signal.SIGTERM,signal.SIG_IGN); '
                f'\n with open({str(marker) + ".tmp"!r},"w") as ready: ready.write(str(os.getpid()))\n'
                f' os.replace({str(marker) + ".tmp"!r},{str(marker)!r}); time.sleep(20)\n'
                'else:\n time.sleep(.15)')
        p = self.start(code)
        first = self.receipt(p)
        deadline = time.monotonic() + 5
        while not marker.exists() and time.monotonic() < deadline:
            time.sleep(.01)
        self.assertTrue(marker.exists())
        child = int(marker.read_text())
        q = self.start('print("second")', kind='perf')
        second = self.receipt(q)
        a = self.finish(p, first)
        b = self.finish(q, second)
        self.assertEqual(a['status'], 'pass')
        self.assertTrue(a['cleanup_complete'])
        self.assertGreaterEqual(b['start'], a['end'])
        self.assertFalse(Path(f'/proc/{child}').exists())

    def test_interrupt_child_and_grandchild_and_failed_parent_cleanup(self):
        for interrupt in (False, True):
            marker = self.root / ('ready-' + str(interrupt))
            code = ('import os,signal,time; p=os.fork();\n'
                    'if p==0:\n os.setsid(); signal.signal(signal.SIGTERM,signal.SIG_IGN); '
                    f'\n with open({str(marker) + ".tmp"!r},"w") as ready: ready.write(str(os.getpid()))\n'
                    f' os.replace({str(marker) + ".tmp"!r},{str(marker)!r}); time.sleep(20)\n'
                    'else:\n ' + ('time.sleep(20)' if interrupt else 'time.sleep(.1); raise SystemExit(9)'))
            p = self.start(code)
            path = self.receipt(p)
            deadline = time.monotonic() + 5
            while not marker.exists() and time.monotonic() < deadline:
                time.sleep(.01)
            self.assertTrue(marker.exists())
            if interrupt:
                p.send_signal(signal.SIGINT)
            data = self.finish(p, path)
            self.assertEqual(data['status'], 'interrupted' if interrupt else 'command_failed')
            self.assertTrue(data['cleanup_complete'])
            self.assertFalse(Path('/proc/' + marker.read_text()).exists())

    def test_jobs_bounds_and_environment_override(self):
        runner = str(self.root / 'tools/work_run.py')
        for jobs in ('0', '17'):
            result = subprocess.run([sys.executable, runner, '--jobs', jobs, 'cpu', '--',
                                     sys.executable, '-c', 'pass'], cwd=self.root,
                                    capture_output=True, text=True, timeout=5)
            self.assertEqual(result.returncode, 2)
            self.assertIn('jobs in [1, 16]', result.stderr)
        process = subprocess.Popen([sys.executable, runner, '--jobs', '16', 'cpu', '--',
                                    sys.executable, '-c',
                                    'import os; print(os.environ["CARGO_BUILD_JOBS"])'],
                                   env={**os.environ, 'CARGO_BUILD_JOBS': '999'}, cwd=self.root,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        path = self.receipt(process)
        data = self.finish(process, path)
        self.assertEqual(data['status'], 'pass')
        self.assertEqual(data['cargo_build_jobs'], 16)
        self.assertEqual((path.parent / 'command.log').read_text(), '16\n')

    def test_cleanup_uncertainty_never_passes(self):
        code = ("import sys; sys.path.insert(0, 'tools'); import work_run; "
                "work_run.cleanup=lambda grace: False; "
                "sys.exit(work_run.main(['cpu', '--', sys.executable, '-c', 'pass']))")
        p = subprocess.Popen([sys.executable, '-c', code], cwd=self.root,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        data = self.finish(p, self.receipt(p))
        self.assertEqual(data['status'], 'cleanup_uncertain')
        self.assertNotEqual(p.returncode, 0)

    def test_cancel_during_manifest_does_not_spawn(self):
        marker = self.root / 'should-not-exist'
        code = ("import sys,os,signal; sys.path.insert(0, 'tools'); import work_run; "
                "original=work_run.sources; "
                "work_run.sources=lambda: (os.kill(os.getpid(),signal.SIGINT),original())[1]; "
                f"sys.exit(work_run.main(['cpu', '--', sys.executable, '-c', \"open({str(marker)!r},'w').close()\"]))")
        process = subprocess.Popen([sys.executable, '-c', code], cwd=self.root,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        data = self.finish(process, self.receipt(process))
        self.assertEqual(data['status'], 'interrupted')
        self.assertNotEqual(process.returncode, 0)
        self.assertFalse(marker.exists())
        self.assertNotIn('child_pid', data)

    def test_source_mismatch_fails(self):
        p = self.start('from pathlib import Path; Path("README.md").write_text("changed")')
        data = self.finish(p, self.receipt(p))
        self.assertEqual(data['status'], 'source_mismatch')
        self.assertIn('README.md', data['changed_sources'])

    def test_atomic_replace_failure_keeps_previous_receipt(self):
        spec = importlib.util.spec_from_file_location('work_run', RUNNER)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        path = self.root / 'receipt.json'
        module.atomic_json(path, {'status': 'running'})
        from unittest import mock
        with mock.patch.object(module.os, 'replace', side_effect=OSError('fixture')):
            with self.assertRaises(OSError):
                module.atomic_json(path, {'status': 'pass'})
        self.assertEqual(json.loads(path.read_text()), {'status': 'running'})
        path.with_suffix('.tmp').unlink()
        # Directory-open/fsync failures must happen before PASS publication.
        with mock.patch.object(module.os, 'open', side_effect=OSError('directory durability failure')):
            with self.assertRaises(OSError):
                module.atomic_json(path, {'status': 'pass'})
        self.assertEqual(json.loads(path.read_text()), {'status': 'running'})



if __name__ == '__main__':
    unittest.main()
