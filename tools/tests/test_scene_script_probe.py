import json
import io
import os
from pathlib import Path
import resource
import selectors
import struct
import sys
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).parents[1]))
import scene_script_probe as probe


def mock_stdout(child, data):
    reader, writer = os.pipe()
    with os.fdopen(writer, 'wb') as stream:
        stream.write(data)
    child.stdout = os.fdopen(reader, 'rb', buffering=0)


class SceneScriptProbeTests(unittest.TestCase):
    def test_patch_preserves_other_bytes_and_numeric_lexemes(self):
        source = b'{ "a": [0, {"value": 0.23999999999999999, "script":"x\\\"y"}], "z":1e-20 }\r\n'
        result = probe.patch(source, ('a', 1, 'script'), [1, 0, 0])
        self.assertEqual(result, source.replace(b'"x\\\"y"', b'[1, 0, 0]'))
        with self.assertRaises(ValueError):
            probe.patch(source, ('a', 3), 0)
        with self.assertRaises(ValueError):
            probe.patch(b'{"x":1,"x":2}', ('x',), 3)

    def test_whole_color_replacement_removes_user_and_script(self):
        source = b'{"color":{"user":"scheme","value":".2 .3 .4","script":"old"},"alpha":0.24}'
        result = probe.patch(source, ('color',), [0, 1, 1])
        self.assertEqual(json.loads(result), dict(color=[0, 1, 1], alpha=.24))
        self.assertTrue(result.endswith(b',"alpha":0.24}'))

    def test_prepare_controls_change_only_authorized_leaf(self):
        scene = {'objects': [{'effects': [{}, {'passes': [{'constantshadervalues': {
            'color': {'script': 'actual fixture', 'user': 'scheme', 'value': '1 0 0'},
            'alpha': {'user': 'alpha', 'value': .24}}}]}]}]}
        project = {'general': {'properties': {'tint': {'value': True}, 'alpha': {'value': .25}}}}
        scene_bytes, project_bytes = json.dumps(scene).encode(), json.dumps(project).encode()
        with tempfile.TemporaryDirectory() as temp:
            cases = probe.prepare(Path(temp), project_bytes, b'fixture package', scene_bytes)
            for (group, label), path in cases.items():
                self.assertEqual((path / 'scene.pkg').read_bytes(), b'fixture package')
                actual_project = json.loads((path / 'project.json').read_bytes())
                if group == 'disabled':
                    self.assertIs(probe.at(actual_project, ('general', 'properties', 'tint', 'value')), False)
                else:
                    self.assertIs(probe.at(actual_project, ('general', 'properties', 'tint', 'value')), True)
                self.assertEqual(probe.at(actual_project, ('general', 'properties', 'alpha', 'value')),
                                 0 if group == 'alpha0' else .25)
                if group != 'syntax' and label == 'original':
                    self.assertFalse((path / 'scene.json').exists())
                else:
                    actual_scene = json.loads((path / 'scene.json').read_bytes())
                    expected = json.loads(scene_bytes)
                    parent = probe.at(expected, probe.COLOR[:-1])
                    if group == 'syntax':
                        parent['color']['script'] = 'export function update( {'
                    else:
                        parent['color'] = [1, 0, 0] if label == 'red' else [0, 1, 1]
                    self.assertEqual(actual_scene, expected)
            with self.assertRaises(FileExistsError):
                probe.prepare(Path(temp), project_bytes, b'fixture package', scene_bytes)

    def test_exact_comparison_detects_one_component_and_rejects_wrong_size(self):
        with patch.object(probe, 'RAW_BYTES', 8):
            self.assertTrue(probe.compare(b'abcdefgh', b'abcdefgh')['equal'])
            self.assertEqual(probe.compare(b'abcdefgh', b'abcdefgH'),
                             dict(equal=False, differing_components=1,
                                  first_mismatch=dict(component=7, left=104, right=72)))
            with self.assertRaises(ValueError):
                probe.compare(b'', b'')

    def test_expected_failure_never_accepts_png_timeout_or_wrong_diagnostic(self):
        probe.verdict(1, False, True, b'expected')
        probe.verdict(0, True, False, None)
        for code, exists, diagnostic in ((0, False, True), (1, True, True),
                                         (124, False, True), (1, False, False)):
            with self.assertRaises(ValueError):
                probe.verdict(code, exists, diagnostic, b'expected')
        with self.assertRaises(ValueError):
            probe.verdict(0, False, False, None)

    def test_read_identity_rejects_changed_input(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / 'input'
            path.write_bytes(b'old')
            digest = probe.corpus.sha(b'old')
            self.assertEqual(probe.checked(path, digest, 8), b'old')
            path.write_bytes(b'new')
            with self.assertRaises(ValueError):
                probe.checked(path, digest, 8)
            with self.assertRaises(FileExistsError):
                probe.write_new(path, b'stale')

    def test_failed_command_receipts_keep_signal_timeout_spawn_and_wait_failure(self):
        for outcome in (-11, 124, 137, 'spawn', 'wait'):
            with self.subTest(outcome=outcome), tempfile.TemporaryDirectory() as temp:
                log, records = Path(temp) / 'command.log', []
                child = Mock(pid=123)
                child.wait.side_effect = ([probe.subprocess.TimeoutExpired('fixture', 16), -9]
                                          if outcome == 'wait' else [outcome])

                def start(*args, **kwargs):
                    if outcome == 'spawn':
                        raise FileNotFoundError('fixture missing launcher')
                    mock_stdout(child, b'fixture partial crash log\n')
                    return child

                with patch.object(probe.subprocess, 'Popen', side_effect=start):
                    with self.assertRaises((ValueError, FileNotFoundError, probe.subprocess.TimeoutExpired)):
                        probe.run_command(['/fixture-app'], log, Path('/fixture-timeout'), 12, records)
                self.assertEqual(len(records), 1)
                item = records[0]
                self.assertEqual(item['status'], 'failed')
                self.assertIn('GNU timeout supervisor', item['observed_process'])
                self.assertNotIn('target_signal', item)
                self.assertEqual(item['log_bytes'], 0 if outcome == 'spawn'
                                 else len(b'fixture partial crash log\n'))
                self.assertEqual(json.loads(log.with_suffix('.command.json').read_bytes()), item)
                if outcome == 'spawn':
                    self.assertIsNone(item['returncode'])
                    self.assertFalse(item['direct_child_reaped'])
                    self.assertIn('FileNotFoundError', item['error'])
                else:
                    code = -9 if outcome == 'wait' else outcome
                    self.assertEqual(item['returncode'], code)
                    self.assertEqual(item['signal'], -code if code < 0 else None)
                    self.assertEqual(item['exit_code'], code if code >= 0 else None)
                    self.assertTrue(item['direct_child_reaped'])
                if outcome == 'wait':
                    child.kill.assert_called_once()
                    self.assertIn('TimeoutExpired', item['error'])

    def test_first_capture_crash_is_in_failed_summary_before_any_comparison(self):
        scene = {'objects': [{'effects': [{}, {'passes': [{'constantshadervalues': {
            'color': {'script': 'fixture', 'user': 'scheme', 'value': '1 0 0'}}}]}]}]}
        metadata = {'general': {'properties': {'tint': {'value': True}, 'alpha': {'value': .25}}}}
        with tempfile.TemporaryDirectory() as temp:
            args = SimpleNamespace(output=Path(temp) / 'output', assets=Path(temp),
                                   render_node=Path('/dev/dri/renderD128'))
            loaded = (json.dumps(metadata).encode(), b'fixture package', json.dumps(scene).encode(),
                      {name: b'fixture ELF' for name in ('app', 'worker', 'ffmpeg', 'timeout', 'bwrap')}, b'{}')
            child = Mock(pid=123)
            child.wait.return_value = -11

            def start(*unused, **kwargs):
                mock_stdout(child, b'scene fixture\ntimeout: monitored command dumped core\n')
                return child

            with patch.object(probe.subprocess, 'Popen', side_effect=start):
                with self.assertRaisesRegex(ValueError, 'timeout/spawn/signal'):
                    probe.probe(args, loaded)
            summary = json.loads((args.output / 'summary.json').read_bytes())
            self.assertEqual(summary['status'], 'failed')
            self.assertEqual(summary['comparisons'], [])
            self.assertEqual(len(summary['commands']), 1)
            item = summary['commands'][0]
            self.assertEqual((item['returncode'], item['signal']), (-11, 11))
            self.assertEqual(item['status'], 'failed')
            self.assertNotIn('--script-worker', item['argv'])
            self.assertFalse((args.output / 'base-red-0.png').exists())
            self.assertEqual((args.output / 'base-red-0.png.partial').read_bytes(), b'')
            self.assertEqual(item['file_limit_policy'], probe.GPU_FILE_BYTES)

    def test_pipe_overflow_stores_at_most_cap_and_records_observed_extra_byte(self):
        for label in ('log', 'png'):
            with self.subTest(channel=label):
                reader, writer = os.pipe()
                with os.fdopen(writer, 'wb') as stream:
                    stream.write(b'x' * 65)
                sink, counters = io.BytesIO(), {}
                with os.fdopen(reader, 'rb') as stream:
                    with self.assertRaisesRegex(ValueError, 'before persistence'):
                        probe.collect_pipes([(label, stream, sink, 64)], time.monotonic() + 2, counters)
                self.assertEqual(sink.getvalue(), b'x' * 64)
                self.assertEqual(counters[label]['observed_bytes'], 65)
                self.assertTrue(counters[label]['overflow'])

    def test_simultaneous_log_png_larger_than_pipe_capacity_drain_without_deadlock(self):
        # One writer alternates writes: draining either channel to EOF first would deadlock.
        pairs = [os.pipe(), os.pipe()]
        errors = []

        def write():
            try:
                for unused in range(64):
                    for reader, writer in pairs:
                        os.write(writer, b'z' * 4096)
            except OSError as error:
                errors.append(error)
            finally:
                for reader, writer in pairs:
                    os.close(writer)

        thread = threading.Thread(target=write)
        readers = [os.fdopen(reader, 'rb', buffering=0) for reader, writer in pairs]
        sinks, counters = [io.BytesIO(), io.BytesIO()], {}
        thread.start()
        try:
            probe.collect_pipes([(name, reader, sink, 262144) for name, reader, sink
                                 in zip(('log', 'png'), readers, sinks)], time.monotonic() + 4, counters)
        finally:
            for reader in readers:
                reader.close()
            thread.join(timeout=2)
        self.assertFalse(thread.is_alive())
        self.assertEqual(errors, [])
        self.assertEqual([len(sink.getvalue()) for sink in sinks], [262144, 262144])
        self.assertTrue(all(counter['eof'] for counter in counters.values()))

    def test_pipe_overflow_kills_and_reaps_owned_wrapper_without_publishing_png(self):
        with tempfile.TemporaryDirectory() as temp:
            directory, records = Path(temp), []
            child = Mock(pid=123)
            child.wait.return_value = -9

            def start(*unused, **kwargs):
                self.assertIs(kwargs['stdout'], probe.subprocess.PIPE)
                self.assertTrue(kwargs['close_fds'])
                self.assertEqual(len(kwargs['pass_fds']), 1)
                mock_stdout(child, b'fixture log')
                os.write(kwargs['pass_fds'][0], b'123456789')
                return child

            executables = {key: directory / key for key in ('app', 'worker', 'bwrap', 'timeout')}
            png = directory / 'out.png'
            with patch.object(probe.subprocess, 'Popen', side_effect=start), patch.object(probe, 'PNG_BYTES', 8):
                with self.assertRaisesRegex(ValueError, 'png pipe byte limit'):
                    probe.capture_command(executables, directory, directory, None, png, 0, True,
                                          directory / 'out.log', records)
            child.kill.assert_called_once()
            self.assertTrue(records[0]['direct_child_reaped'])
            self.assertEqual(records[0]['partial_png_bytes'], 8)
            self.assertEqual(png.with_suffix('.png.partial').read_bytes(), b'12345678')
            self.assertFalse(png.exists())
            self.assertEqual(json.loads((directory / 'out.command.json').read_bytes()), records[0])

    def test_file_caps_never_raise_inherited_limits_and_core_is_zero(self):
        for policy in (probe.CPU_FILE_BYTES, probe.GPU_FILE_BYTES):
            for inherited, expected in (((1 << 20, 1 << 20), 1 << 20),
                                        ((resource.RLIM_INFINITY, resource.RLIM_INFINITY), policy)):
                with self.subTest(policy=policy, inherited=inherited), \
                     patch.object(probe.resource, 'getrlimit', return_value=inherited), \
                     patch.object(probe.resource, 'setrlimit') as setter:
                    probe.set_file_limit(policy)
                    self.assertEqual(setter.call_args_list[0].args,
                                     (resource.RLIMIT_FSIZE, (expected, expected)))
                    self.assertEqual(setter.call_args_list[1].args, (resource.RLIMIT_CORE, (0, 0)))

    def test_negative_failed_and_partial_captures_never_publish_final_png(self):
        for code, data, negative in ((1, b'', b'expected'), (1, b'partial', b'expected'),
                                     (0, b'partial', None), (1, b'partial', None)):
            with self.subTest(code=code, data=data, negative=negative), tempfile.TemporaryDirectory() as temp:
                png = Path(temp) / 'out.png'
                partial = png.with_suffix('.png.partial')
                partial.write_bytes(data)
                if code == 1 and not data and negative:
                    self.assertIsNone(probe.accept_png(dict(exit_code=code), png, b'expected', negative))
                else:
                    with self.assertRaises(ValueError):
                        probe.accept_png(dict(exit_code=code), png, b'expected', negative)
                self.assertFalse(png.exists())
                self.assertEqual(partial.read_bytes(), data)

    def test_readonly_recipe_has_only_explicit_devices_and_no_output_bind(self):
        executables = {key: Path('/staged') / key for key in ('app', 'worker', 'bwrap')}
        argv = probe.read_only_gpu_command(executables, Path('/input'), Path('/shared-assets'),
                                           Path('/dev/dri/renderD128'), ['/app/engine'])
        for option in ('--unshare-user', '--unshare-pid', '--unshare-net', '--clearenv', '--die-with-parent'):
            self.assertIn(option, argv)
        devices = [argv[index + 1:index + 3] for index, value in enumerate(argv) if value == '--dev-bind']
        self.assertEqual(devices, [['/dev/null', '/dev/null'], ['/dev/urandom', '/dev/urandom'],
                                   ['/dev/dri/renderD128', '/dev/dri/renderD128']])
        self.assertNotIn('--bind', argv)
        self.assertNotIn('--dev', argv)
        self.assertEqual([argv[index + 1] for index, value in enumerate(argv) if value == '--remount-ro'],
                         ['/dev', '/'])

    def test_pipe_deadline_and_decode_failure_cannot_publish_png(self):
        reader, writer = os.pipe()
        try:
            with os.fdopen(reader, 'rb') as stream:
                with self.assertRaises(probe.subprocess.TimeoutExpired):
                    probe.collect_pipes([('png', stream, io.BytesIO(), 8)], time.monotonic(), {})
        finally:
            os.close(writer)
        scene = {'objects': [{'effects': [{}, {'passes': [{'constantshadervalues': {
            'color': {'script': 'fixture'}}}]}]}]}
        metadata = {'general': {'properties': {'tint': {'value': True}, 'alpha': {'value': .25}}}}
        with tempfile.TemporaryDirectory() as temp:
            args = SimpleNamespace(output=Path(temp) / 'output', assets=Path(temp), render_node=None)
            loaded = (json.dumps(metadata).encode(), b'package', json.dumps(scene).encode(),
                      {key: b'fixture ELF' for key in ('app', 'worker', 'ffmpeg', 'timeout', 'bwrap')}, b'{}')
            image = (b'\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x0dp\x00\x00\x05\xa0'
                     b'\x00\x00\x00\x00IEND\xaeB`\x82')

            def start(*unused, **kwargs):
                child = Mock(pid=123)
                mock_stdout(child, b'fixture decoder rejected input')
                if kwargs['pass_fds']:
                    os.write(kwargs['pass_fds'][0], image)
                    child.wait.return_value = 0
                else:
                    child.wait.return_value = 1
                return child

            with patch.object(probe.subprocess, 'Popen', side_effect=start):
                with self.assertRaisesRegex(ValueError, 'PNG decoder failed'):
                    probe.probe(args, loaded)
            self.assertFalse((args.output / 'base-red-0.png').exists())
            self.assertEqual((args.output / 'base-red-0.png.partial').read_bytes(), image)
            summary = json.loads((args.output / 'summary.json').read_bytes())
            self.assertEqual(summary['status'], 'failed')
            self.assertEqual(len(summary['commands']), 2)


@unittest.skipUnless(os.environ.get('WLR_PROBE_BWRAP') and os.environ.get('WLR_PROBE_BWRAP_SHA256'),
                     'explicit ENV CPU namespace appointment required; a skip is not namespace evidence')
class SceneScriptNamespaceTests(unittest.TestCase):
    def test_real_readonly_namespace_denies_regular_output_but_allows_anonymous_memfd(self):
        bwrap = Path(os.environ['WLR_PROBE_BWRAP'])
        probe.checked(bwrap, os.environ['WLR_PROBE_BWRAP_SHA256'], 8 << 20)
        inherited = resource.getrlimit(resource.RLIMIT_FSIZE)
        self.assertTrue(all(value == resource.RLIM_INFINITY or value >= probe.GPU_FILE_BYTES
                            for value in inherited), 'ENV must explicitly provide >=1GiB inherited FSIZE')
        # No GPU. Same namespace and pipes, with trusted Python replacing only App.
        code = r'''
import errno, fcntl, json, os, resource, stat, sys
for path in ('/tmp/overlimit.png', '/project/overlimit.png', '/assets/overlimit.png', '/home/overlimit.log'):
    try:
        fd = os.open(path, os.O_CREAT | os.O_WRONLY | os.O_EXCL, 0o600)
    except OSError as error:
        assert error.errno == errno.EROFS, (path, error.errno)
    else:
        os.close(fd)
        raise AssertionError('regular output was writable: ' + path)
for entry in os.listdir('/proc/self/fd'):
    try:
        fd = int(entry)
        info = os.fstat(fd)
        flags = fcntl.fcntl(fd, fcntl.F_GETFL)
    except OSError:
        continue
    assert not (stat.S_ISREG(info.st_mode) and flags & os.O_ACCMODE != os.O_RDONLY), entry
assert resource.getrlimit(resource.RLIMIT_FSIZE) == (1 << 30, 1 << 30)
assert resource.getrlimit(resource.RLIMIT_CORE) == (0, 0)
fd = os.memfd_create('ss-anonymous-control', os.MFD_CLOEXEC)
os.ftruncate(fd, 1 << 30)
assert os.fstat(fd).st_size == 1 << 30
os.close(fd)
# Mock worker policy only; separate production worker gate remains mandatory.
import subprocess
worker = subprocess.run([sys.executable, '-c', 'import resource; '
    'resource.setrlimit(resource.RLIMIT_FSIZE,(64<<20,64<<20)); '
    'assert resource.getrlimit(resource.RLIMIT_CORE)==(0,0)'], check=True)
os.write(int(sys.argv[1]), b'bounded-pipe-fixture')
print(json.dumps({'readonly_regular_output': True, 'anonymous_memfd_bytes': 1 << 30,
                  'private_pid': os.getpid(), 'mock_worker_file_bytes': 64 << 20}))
'''
        with tempfile.TemporaryDirectory() as temp:
            directory, records = Path(temp), []
            executables = dict(bwrap=bwrap, app=Path(sys.executable).resolve(), worker=Path('/usr/bin/true'))
            read_fd, write_fd = os.pipe2(os.O_CLOEXEC)
            partial = directory / 'cpu.png.partial'
            with os.fdopen(read_fd, 'rb', buffering=0) as reader, os.fdopen(write_fd, 'wb', buffering=0) as writer:
                argv = probe.read_only_gpu_command(executables, directory, directory, None,
                                                    ['/app/engine', '-c', code, str(writer.fileno())])
                item, log = probe.run_command(argv, directory / 'cpu.log', Path('/usr/bin/timeout'), 5,
                                              records, png_channel=(reader, writer, partial))
            self.assertEqual(item['exit_code'], 0, log.decode(errors='replace'))
            self.assertTrue(json.loads(log)['readonly_regular_output'])
            self.assertEqual(partial.read_bytes(), b'bounded-pipe-fixture')
            self.assertTrue(item['pipes']['png']['eof'])
            self.assertFalse((directory / 'overlimit.png').exists())


@unittest.skipUnless(os.environ.get('WLR_PROBE_SCRIPT_WORKER') and os.environ.get('WLR_PROBE_SCRIPT_WORKER_SHA256'),
                     'ENV must bind the accepted real production worker ELF; mock cap is not sufficient')
class SceneScriptWorkerCapTests(unittest.TestCase):
    def test_real_worker_prepare_accept_tick_preserves_one_gib_and_one_mib_inherited_caps(self):
        self.exercise_worker_caps(
            b'export function update(value) { return {x:Date.now()/1000,y:2,z:3}; }', rejected=False)

    def test_real_worker_undefined_vec3_constructor_remains_engine_fault(self):
        # The original invalid fixture must remain a rejection, never a cap success.
        self.exercise_worker_caps(
            b'export function update(value) { return new Vec3(Date.now()/1000,2,3); }', rejected=True)

    def exercise_worker_caps(self, source, *, rejected):
        worker = Path(os.environ['WLR_PROBE_SCRIPT_WORKER'])
        binary = probe.checked(worker, os.environ['WLR_PROBE_SCRIPT_WORKER_SHA256'], 512 << 20)
        self.assertTrue(binary.startswith(b'\x7fELF'))

        def transaction(sequence, revision):
            return struct.pack('<6Q', 7, sequence, revision, 0, 1, 0)

        def tick_input(sequence, revision, epoch):
            return transaction(sequence, revision) + struct.pack('<3dQ', 1, 0, 0, epoch)

        for inherited, expected in ((1 << 30, 64 << 20), (1 << 20, 1 << 20)):
            with self.subTest(inherited=inherited):
                host = resource.getrlimit(resource.RLIMIT_FSIZE)
                self.assertTrue(all(value == resource.RLIM_INFINITY or value >= inherited for value in host),
                                'ENV must provide sufficient inherited budget without raising any harness hard cap')

                def limits():
                    resource.setrlimit(resource.RLIMIT_FSIZE, (inherited, inherited))
                    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))

                child = probe.subprocess.Popen([str(worker)], stdin=probe.subprocess.PIPE,
                                                stdout=probe.subprocess.PIPE, stderr=probe.subprocess.DEVNULL,
                                                close_fds=True, preexec_fn=limits)
                try:
                    def exchange(payload):
                        # Current first-party protocol.rs: bounded LE-u32 frame, tags1/2/3.
                        self.assertLess(len(payload), 4096)
                        child.stdin.write(struct.pack('<I', len(payload)) + payload)
                        child.stdin.flush()
                        result = bytearray()
                        target = 4
                        deadline = time.monotonic() + 2
                        with selectors.DefaultSelector() as selector:
                            selector.register(child.stdout, selectors.EVENT_READ)
                            while len(result) < target:
                                remaining = deadline - time.monotonic()
                                self.assertGreater(remaining, 0, 'real worker response deadline')
                                self.assertTrue(selector.select(remaining), 'real worker response timeout')
                                chunk = os.read(child.stdout.fileno(), target - len(result))
                                self.assertTrue(chunk, 'real worker exited before response')
                                result.extend(chunk)
                                if len(result) == 4:
                                    size = struct.unpack('<I', result)[0]
                                    self.assertTrue(0 < size <= 256)
                                    target = 4 + size
                        return bytes(result[4:])

                    prepare = (b'\x01' + tick_input(1, 0, 0)
                               + struct.pack('<5Q', 4 << 20, 64 << 20, 256 << 10, 100000000, 5000000) + source)
                    response = exchange(prepare)
                    if rejected:
                        self.assertEqual(response, b'\x03\x06', 'undefined constructor must be Fault(Engine)')
                        self.assertEqual(child.wait(timeout=2), 0, 'fault response must terminate the worker')
                    else:
                        self.assertEqual(response, b'\x01' + transaction(1, 0) + struct.pack('<3d', 0, 2, 3))
                        self.assertEqual(exchange(b'\x03' + transaction(1, 0) + struct.pack('<Q', 1)), b'\x02')
                        lines = Path(f'/proc/{child.pid}/limits').read_text().splitlines()
                        for name, cap in (('Max file size', expected), ('Max core file size', 0)):
                            line = next(line for line in lines if line.startswith(name))
                            self.assertEqual(line[len(name):].split()[:2], [str(cap), str(cap)])
                        self.assertEqual(exchange(b'\x02' + tick_input(2, 1, 5000)),
                                         b'\x01' + transaction(2, 1) + struct.pack('<3d', 5, 2, 3))
                finally:
                    child.kill()
                    status = child.wait(timeout=2)
                    child.stdin.close()
                    child.stdout.close()
                print(json.dumps(dict(real_worker_sha256=probe.corpus.sha(binary), inherited=inherited,
                                      observed_file_cap=None if rejected else expected,
                                      core=None if rejected else 0,
                                      expected_engine_fault=rejected,
                                      prepare_accept_tick='NOT_RUN_REJECTED' if rejected else 'PASS',
                                      killed_worker_returncode=status, direct_child_reaped=True)))


if __name__ == '__main__':
    unittest.main()
