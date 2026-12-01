"""CPU-only launcher contract tests; no Steam data or ffprobe."""
import importlib.util
import hashlib
import json
from pathlib import Path
import os
import subprocess
import tempfile
import time
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location('video_inventory', Path(__file__).with_name('inventory.py'))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class InventoryTests(unittest.TestCase):
    def setUp(self):
        module.CANCELLED = False
        module.TERMINAL_REASON = None

    def tearDown(self):
        module.CANCELLED = False
        module.TERMINAL_REASON = None

    def case_and_probe(self, directory, body):
        path = Path(directory)
        media = path / 'clip'
        media.write_bytes(b'original media')
        case = {'case_id': '0' * 24, 'private_path': directory, 'entrypoint': 'clip',
                'content': {'files': [{'path': 'clip', 'status': 'HASHED',
                                      'sha256': hashlib.sha256(media.read_bytes()).hexdigest()}]}}
        probe = path / 'probe'
        probe.write_text('#!/usr/bin/python3\n' + body)
        probe.chmod(0o700)
        return case, module.secure_open(probe)

    def test_rust_cleanup_fault_latches_and_next_actual_case_never_spawns(self):
        with tempfile.TemporaryDirectory() as directory:
            marker = Path(directory) / 'spawned'
            body = f"open({str(marker)!r}, 'a').write('spawn\\n')\nprint('{{\"inspection\":\"failed\",\"kind\":\"cleanup\",\"reason\":\"failed join\"}}')\n"
            case, fd = self.case_and_probe(directory, body)
            try:
                first = module.inspect_case(case, fd, time.monotonic() + 3, [4096])
                second = module.inspect_case(case, fd, time.monotonic() + 3, [4096])
                self.assertEqual(first['reason'], 'rust_cleanup_unconfirmed')
                self.assertEqual(second['inspection'], 'not_run')
                self.assertEqual(second['admission']['status'], 'unknown')
                self.assertEqual(marker.read_text(), 'spawn\n')
                self.assertEqual(module.TERMINAL_REASON, 'rust_cleanup_unconfirmed')
            finally:
                os.close(fd)

    def test_actual_case_hash_protocol_and_postprobe_mutation_controls(self):
        for mode in ('hash', 'protocol', 'mutation'):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory:
                marker = Path(directory) / 'spawned'
                body = f"open({str(marker)!r}, 'w').write('yes')\n"
                if mode == 'mutation':
                    body += f"open({str(Path(directory) / 'clip')!r}, 'wb').write(b'replaced media')\n"
                body += "print('not json')\n" if mode == 'protocol' else "print('{\"inspection\":\"ok\",\"facts\":{},\"admission\":{\"status\":\"admitted\"}}')\n"
                case, fd = self.case_and_probe(directory, body)
                if mode == 'hash':
                    case['content']['files'][0]['sha256'] = '0' * 64
                try:
                    result = module.inspect_case(case, fd, time.monotonic() + 3, [4096])
                    self.assertEqual(result['inspection'], 'launcher_error')
                    self.assertEqual(result['integrity'], 'unverified')
                    self.assertEqual(result['admission']['status'], 'unknown')
                    self.assertEqual(marker.exists(), mode != 'hash')
                    if mode == 'mutation':
                        self.assertEqual(result['reason'], 'media_changed')
                finally:
                    os.close(fd)

    def test_timeout_reaps_setsid_descendant_and_blocks_later_case(self):
        with tempfile.TemporaryDirectory() as directory:
            pids = Path(directory) / 'pids'
            script = ("import os,time;child=os.fork();"
                      "os.setsid() if child == 0 else None;"
                      f"open({str(pids)!r},'w').write(str(os.getpid())+' '+str(child)) if child else None;"
                      "time.sleep(30)")
            with open('/dev/null', 'rb') as empty:
                with self.assertRaises(module.InventoryError):
                    module.run_owned(['/usr/bin/python3', '-I', '-c', script], empty, time.monotonic() + 0.5)
            self.assertTrue(pids.exists(), 'actual child/grandchild must have started')
            for pid in map(int, pids.read_text().split()):
                self.assertFalse(Path(f'/proc/{pid}').exists(), 'owned child was not reaped')
            case, fd = self.case_and_probe(directory, "raise RuntimeError('must not launch')\n")
            try:
                self.assertEqual(module.inspect_case(case, fd, time.monotonic() + 3, [4096])['inspection'], 'not_run')
            finally:
                os.close(fd)

    def test_selector_constructor_failure_cannot_spawn_child(self):
        with mock.patch.object(module.selectors, 'DefaultSelector', side_effect=OSError('EMFILE')), \
                mock.patch.object(module.subprocess, 'Popen') as spawn:
            with open('/dev/null', 'rb') as empty:
                with self.assertRaisesRegex(OSError, 'EMFILE'):
                    module.run_owned(['/bin/true'], empty, time.monotonic() + 2)
            spawn.assert_not_called()

    def test_spawn_failure_closes_already_created_selector(self):
        selector = mock.Mock()
        with mock.patch.object(module.selectors, 'DefaultSelector', return_value=selector), \
                mock.patch.object(module.subprocess, 'Popen', side_effect=OSError('spawn failed')), \
                mock.patch.object(module._RUNNER, 'cleanup') as cleanup:
            with open('/dev/null', 'rb') as empty:
                with self.assertRaisesRegex(OSError, 'spawn failed'):
                    module.run_owned(['/bin/true'], empty, time.monotonic() + 2)
            selector.close.assert_called_once()
            cleanup.assert_not_called()

    def test_preexisting_unrelated_child_survives_refused_launch(self):
        # The guard must refuse before spawning or cleaning anything. This child
        # belongs to the test owner, not the sequential metadata operation.
        child = subprocess.Popen(['/bin/sleep', '30'])
        try:
            with open('/dev/null', 'rb') as empty:
                with self.assertRaisesRegex(module.RetirementError, 'unexpected_preexisting_child'):
                    module.run_owned(['/bin/true'], empty, time.monotonic() + 2)
            self.assertIsNone(child.poll(), 'refusal must not signal an unrelated child')
        finally:
            child.terminate()
            child.wait(timeout=2)

    def test_denominator_duplicates_and_safe_entry(self):
        cases = [{'case_id': f'{i:024x}', 'classification': 'video'} for i in range(43)]
        self.assertEqual(len(module.select_cases({'entries': cases}, 43)), 43)
        for entries in (cases[:-1], cases + [cases[0]]):
            with self.assertRaises(module.InventoryError):
                module.select_cases({'entries': entries}, 43)
        for path in ('../x', 'a/../x', '/x', 'a//b', 'a\\b', ''):
            self.assertFalse(module.safe_entry(path))
        self.assertTrue(module.safe_entry('video/clip.mp4'))

    def test_retained_hash_identity_and_symlink_rejection(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'clip'
            path.write_bytes(b'original media')
            fd = module.secure_open(path)
            try:
                digest, identity = module.hash_fd(fd, time.monotonic() + 2, [1024])
                path.rename(Path(directory) / 'retained')
                path.write_bytes(b'replaced media')
                digest2, _ = module.hash_fd(fd, time.monotonic() + 2, [1024])
                self.assertEqual(digest, digest2)
                self.assertNotEqual(identity, module.signature(path.stat()))
            finally:
                os.close(fd)
            path.unlink()
            path.symlink_to(Path(directory) / 'retained')
            with self.assertRaises(OSError):
                module.secure_open(path)
            parent = Path(directory) / 'link'
            parent.symlink_to(directory, target_is_directory=True)
            with self.assertRaises(OSError):
                module.secure_open(parent / 'retained')

    def test_owned_output_cap_retires_child(self):
        with open('/dev/null', 'rb') as empty:
            with self.assertRaisesRegex(module.InventoryError, 'helper_output_limit'):
                module.run_owned(['/usr/bin/python3', '-I', '-c', 'import os,time;os.write(1,b"x"*300000);time.sleep(30)'], empty, time.monotonic() + 3)


if __name__ == '__main__':
    unittest.main()
