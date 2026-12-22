"""tools/ignored_gate.py: scanning, classification, filters and commands, without cargo."""
import importlib.util
import json
import subprocess
import tempfile
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

TOOL = Path(__file__).resolve().parents[1] / 'ignored_gate.py'

_spec = importlib.util.spec_from_file_location('ignored_gate', TOOL)
gate = importlib.util.module_from_spec(_spec)
sys.modules['ignored_gate'] = gate  # dataclasses resolve annotations through it
_spec.loader.exec_module(gate)


def ignored(reason, body='', name='t', package='wlr-render', path='crates/wlr-render/src/x.rs'):
    source = f'#[test]\n#[ignore = "{reason}"]\nfn {name}() {{\n{body}\n}}\n'
    [found] = gate.scan_source(package, path, source)
    found.group = gate.classify(found)
    return found


class ScanTest(unittest.TestCase):
    def test_finds_fn_after_other_attributes_and_reads_body_env(self):
        source = '''
#[test]
#[ignore = "requires Vulkan"]
#[cfg(target_os = "linux")]
fn first() {
    let a = std::env::var("WLR_A").unwrap();
    if true { let b = "WLR_B"; }
}
fn after() { let c = "WLR_C"; }
'''
        [found] = gate.scan_source('wlr-render', 'crates/wlr-render/src/x.rs', source)
        self.assertEqual((found.name, found.line, found.reason), ('first', 3, 'requires Vulkan'))
        self.assertEqual(found.env, ('WLR_A', 'WLR_B'))

    def test_bare_ignore_and_doc_comment(self):
        source = '//! it is `#[ignore]`\n#[test]\n#[ignore]\nfn bare() {}\n'
        [found] = gate.scan_source('p', 'x.rs', source)
        self.assertEqual((found.name, found.reason), ('bare', ''))

    def test_shader_worker_helper_call(self):
        self.assertTrue(ignored('requires Vulkan', 'let w = controls::worker().unwrap();')
                        .calls_shader_worker)

    def test_repository_has_no_unclassified_test(self):
        tests = gate.scan()
        self.assertGreater(len(tests), 0)
        self.assertEqual(gate.problems(tests), [])


class ClassifyTest(unittest.TestCase):
    def cases(self, expected, reasons, body=''):
        for reason in reasons:
            with self.subTest(reason=reason):
                self.assertEqual(ignored(reason, body).group, expected)

    def test_runnable_groups(self):
        self.cases('gpu', ['requires Vulkan; exact oracle',
                           'needs a Vulkan GPU; run with --features bench -- --ignored',
                           'requires a Vulkan GPU; run explicitly as the image gate',
                           'requires Vulkan; authored masked sixteen-band audio pulse oracle'])
        self.cases('gpu-shader-worker', ['requires matched WLR_SHADER_WORKER and Vulkan GPU'])
        self.assertEqual(ignored('requires Vulkan', 'controls::worker()').group, 'gpu-shader-worker')
        self.cases('vaapi', ['requires FFmpeg with libx264 and VA-API H.264 decode'])
        self.cases('script-worker', ['ENV supplies WLR_SCRIPT_WORKER_BIN; external timeout5s, serial',
                                     'requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only'])
        self.cases('cef', ['requires explicit CEF158 helper/runtime',
                           'coordinated DEBUG helper native slot',
                           'requires exact CEF158/local audio capture',
                           'requires WLR_CEF_HELPER and WLR_CEF_RUNTIME'])
        pinned = 'requires the pinned CEF158 runtime (WLR_CEF_RUNTIME), the matched wlr-cef-helper and a Vulkan GPU'
        self.assertEqual(ignored(pinned).group, 'cef')
        self.assertEqual(ignored(pinned, path='crates/wlr-web/tests/cef_preset_imports.rs').group,
                         'cef')
        self.assertTrue(gate.GROUPS['cef'].runnable)
        self.assertEqual(ignored('sole operator', '"WLR_MANAGER_SCOPE_FIXTURE"').group, 'kernel-scope')

    def test_skipped_groups(self):
        self.cases('helper', ['owned subprocess helper', 'run by x in a child process'])
        self.cases('desktop', ['needs a running X server', 'needs a running Wayland compositor'])
        self.cases('measurement', ['timing benchmark; run in release', 'measurement, prints timings'])
        self.cases('local-content', ['reads the Steam workshop corpus (WLR_CORPUS_ROOT)',
                                     'requires private accepted receipt'])
        self.cases('appointment', ['Root/ENV GPU appointment only',
                                   'requires matched WLR_SHADER_WORKER and fresh WLR_X_EVIDENCE',
                                   'ENV-only: exact worker procfd/SHA',
                                   'ENV only: first-party WAV -> worker',
                                   'requires Vulkan and WLR_RENDER_PIXEL_BASELINE'])
        self.assertEqual(ignored('explicit Vulkan gate', '"WLR_CAM03_OUTPUT"').group, 'appointment')
        self.assertEqual(ignored('something new').group, 'unclassified')

    def test_cef_filename_is_a_fallback(self):
        path = 'crates/wlr-web/tests/cef_pointer.rs'
        self.assertEqual(ignored('odd oracle', path=path).group, 'cef')
        self.assertEqual(ignored('requires Vulkan', path=path).group, 'gpu')

    def test_cef_audio_needs_a_sink(self):
        self.cases('cef-audio', ['requires CEF and a sink',
                                 'requires CEF and WLR_AUDIO_TEST_SINK',
                                 'requires WLR_WEB_ROUTE_RUNTIME'])
        self.cases('cef-audio', ['requires CEF'], '"WLR_AUDIO_TEST_SINK"')
        self.assertEqual(ignored('requires a sink', path='crates/wlr-web/tests/cef_audio.rs').group,
                         'cef-audio')
        self.assertFalse(gate.GROUPS['cef-audio'].runnable)

    def test_cef_local_content_takes_precedence_over_a_sink(self):
        self.cases('local-content', ['requires CEF and an isolated sink'],
                   '"WLR_CEF_CLOCK_PROJECT_ROOT"')

    def test_libplacebo_group_precedes_ffmpeg(self):
        self.cases('libplacebo', ['requires Vulkan with 16-bit normalized textures and /usr/bin/ffmpeg '
                                  'with libx265 and libplacebo'])

    def test_ffmpeg_group(self):
        self.cases('ffmpeg', ['requires installed FFmpeg and Vulkan; production CLI VFR pixel oracle',
                              'needs offscreen Vulkan and ffmpeg',
                              'requires system FFmpeg with libx264, CPU only',
                              'requires ffprobe to inspect a synthetic video'])
        self.cases('vaapi', ['requires FFmpeg with libx264 and VA-API H.264 decode',
                             'requires FFmpeg with libx264, VA-API H.264 decode and WLR_VIDEO_HWDEC_BIN'])
        self.cases('gpu', ['requires FFmpeg with libx264, a VA-API shim build and Vulkan DMA-BUF import'])
        self.cases('appointment', ['ENV-only bounded FFmpeg + Vulkan appointment',
                                   'requires FFmpeg and fresh WLR_X_EVIDENCE'])
        self.cases('audio', ['requires owned Pulse sink and FFmpeg'])

    def test_shader_is_not_sha(self):
        self.assertEqual(ignored('requires matched WLR_SHADER_WORKER and Vulkan').group,
                         'gpu-shader-worker')

    def test_audio_split(self):
        self.cases('audio', ['requires owned Pulse sink', 'requires WLR_AUDIO_TEST_SINK'])
        self.cases('local-content', ['requires owned Pulse sink'], '"WLR_SCENE_REACTIVE_PROJECT"')
        self.cases('local-content', ['requires owned Pulse sink'], '"WLR_VIDEO_REAL_MEDIA"')
        self.cases('local-content', ['requires unmodified Rick project and owned sink'])
        self.cases('appointment', ['requires Pulse'], '"WLR_AUDIO_EOS_NATIVE_GO"')
        self.cases('appointment', ['requires WLR_AUDIO_MONITOR_RUNTIME=1 and an owned null sink',
                                   'requires WLR_AUDIO_TEST_REAL_SINK_SILENT'])


class CefRuntimeTest(unittest.TestCase):
    def test_explicit_runtime_takes_precedence_over_install_record(self):
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp)
            explicit = data / 'explicit'
            installed = data / 'installed'
            for runtime in (explicit, installed):
                runtime.mkdir()
                (runtime / 'libcef.so').touch()
            record = data / 'wallarium' / 'install.json'
            record.parent.mkdir()
            record.write_bytes(gate.pkg.install_record(None, cef_runtime=str(installed)))
            env = {'HOME': tmp, 'XDG_DATA_HOME': tmp}
            self.assertEqual(gate.cef_runtime(str(explicit), env), explicit)
            self.assertEqual(gate.cef_runtime(None, env), installed)
            (explicit / 'libcef.so').unlink()
            with self.assertRaisesRegex(SystemExit, '--cef-runtime DIR'):
                gate.cef_runtime(str(explicit), env)

    def test_missing_install_record_or_home_refuses(self):
        with tempfile.TemporaryDirectory() as tmp:
            for env in ({}, {'HOME': tmp, 'XDG_DATA_HOME': tmp}):
                with self.subTest(env=env), self.assertRaisesRegex(SystemExit, '--cef-runtime DIR'):
                    gate.cef_runtime(None, env)


class CommandTest(unittest.TestCase):
    def test_filter_groups_names_by_package(self):
        tests = [ignored('requires Vulkan', name='b'), ignored('requires Vulkan', name='a'),
                 ignored('requires Vulkan', name='c', package='wlr-app')]
        self.assertEqual(gate.nextest_filter(tests),
                         '(package(wlr-app) & test(/(^|::)(c)$/)) | '
                         '(package(wlr-render) & test(/(^|::)(a|b)$/))')

    def test_nextest_run_and_serial(self):
        cmd = gate.nextest_command([ignored('requires Vulkan')], 'run', serial=True)
        self.assertEqual(cmd[:10], ['cargo', 'nextest', 'run', '--workspace', '--build-jobs', '6',
                                    '--features', 'wlr-app/bench', '--run-ignored', 'only'])
        self.assertIn('--no-fail-fast', cmd)
        self.assertEqual(cmd[cmd.index('--test-threads') + 1], '1')
        self.assertEqual(cmd[-2], '-E')

    def test_default_run_plans_vaapi_nextest(self):
        stdout = StringIO()
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(stdout):
            (Path(tmp) / 'libcef.so').touch()
            self.assertEqual(gate.main(['run', '--cef-runtime', tmp, '--dry-run']), 0)
        commands = [line for line in stdout.getvalue().splitlines() if line.startswith('+ ')]
        name = 'vaapi_and_cpu_decode_first_video_track_even_when_second_is_default'
        vaapi, = [line for line in commands if name in line]
        self.assertIn('cargo nextest run', vaapi)
        self.assertIn('--run-ignored only', vaapi)
        self.assertIn('package(wlr-video-hwdec)', vaapi)

    def test_run_group_vaapi_builds_the_helper_and_names_it(self):
        stdout = StringIO()
        with redirect_stdout(stdout), patch.dict('os.environ', {'CARGO_TARGET_DIR': '/t'}):
            self.assertEqual(gate.main(['run', '--group', 'vaapi', '--dry-run']), 0)
        build, nextest = [line for line in stdout.getvalue().splitlines() if line.startswith('+ ')]
        self.assertIn('-p wlr-video-hwdec --bin wlr-video-hwdec', build)
        self.assertEqual([arg for arg in nextest.split() if arg.startswith('WLR_')],
                         ['WLR_VIDEO_HWDEC_BIN=/t/debug/wlr-video-hwdec'])
        for name in ('vaapi_and_cpu_decode_first_video_track_even_when_second_is_default',
                     'vaapi_helper_decodes_ahead_only_to_the_owner_limit',
                     'vaapi_dmabuf_matches_cpu_yuv420'):
            self.assertIn(name, nextest)

    def test_run_group_ffmpeg_plans_one_heavy_nextest(self):
        stdout = StringIO()
        with redirect_stdout(stdout):
            self.assertEqual(gate.main(['run', '--group', 'ffmpeg', '--dry-run']), 0)
        commands = [line for line in stdout.getvalue().splitlines() if line.startswith('+ ')]
        self.assertEqual(len(commands), 1, commands)
        self.assertIn('cargo nextest run', commands[0])
        self.assertIn('tools/heavy.sh --exclusive', commands[0])
        self.assertIn('--run-ignored only', commands[0])

    def test_run_group_cef_plans_debug_helper_and_serial_nextest(self):
        stdout = StringIO()
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(stdout), \
                patch.dict('os.environ', {'CARGO_TARGET_DIR': '/t'}):
            (Path(tmp) / 'libcef.so').touch()
            self.assertEqual(gate.main(['run', '--group', 'cef', '--cef-runtime', tmp, '--dry-run']), 0)
        build, nextest = [line for line in stdout.getvalue().splitlines() if line.startswith('+ ')]
        self.assertIn('tools/heavy.sh --exclusive -- cargo build', build)
        self.assertIn('-p wlr-web --bin wlr-cef-helper', build)
        self.assertIn('tools/heavy.sh --exclusive -- cargo nextest run', nextest)
        self.assertIn('--test-threads 1', nextest)
        self.assertCountEqual([arg for arg in nextest.split() if arg.startswith('WLR_')],
                              [f'WLR_CEF_RUNTIME={tmp}', 'WLR_CEF_HELPER=/t/debug/wlr-cef-helper'])

    def test_run_group_cef_refuses_before_build_without_runtime(self):
        stdout = StringIO()
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(stdout), \
                patch.dict('os.environ', {'HOME': tmp, 'XDG_DATA_HOME': tmp}):
            self.assertEqual(gate.main(['run', '--group', 'cef', '--dry-run']), 1)
        self.assertIn('REFUSED: no CEF158 runtime: pass --cef-runtime DIR', stdout.getvalue())
        self.assertNotIn('\n+ ', stdout.getvalue())

    def test_heavy_exclusive_and_slot(self):
        self.assertEqual(gate.heavy(['cargo', 'x', '-j', '6'])[1:3], ['--exclusive', '--'])
        slot = gate.heavy(['cargo', 'x', '--build-jobs', '6', '-j', '6', '--n', '6'],
                          exclusive=False)
        self.assertNotIn('--exclusive', slot)
        self.assertEqual(slot[-6:], ['--build-jobs', '4', '-j', '4', '--n', '6'])

    def test_unit_command_is_isolated_delegated_unit(self):
        cmd = gate.unit_command('/t/bin', 'a::b', 42)
        self.assertEqual(cmd[:5], ['systemd-run', '--user', '--wait', '--pipe', '--collect'])
        for prop in ('Delegate=yes', 'DelegateSubgroup=manager'):
            self.assertEqual(cmd[cmd.index(prop) - 1], '-p')
        self.assertIn('WLR_MANAGER_SCOPE_FIXTURE=1', cmd)
        self.assertIn('--unit=wlr-owned-scope-test-42', cmd)
        self.assertEqual(cmd[cmd.index('/t/bin'):],
                         ['/t/bin', '--exact', 'a::b', '--ignored', '--test-threads=1'])

    def test_worker_env_points_at_debug_binaries(self):
        env = gate.worker_env(Path('/t'))
        self.assertEqual(env['WLR_SHADER_WORKER'], '/t/debug/wlr-shader-worker')
        self.assertEqual(env['WLR_SCRIPT_WORKER_BIN'], env['WLR_APP_SCRIPT_WORKER'])
        self.assertEqual(env['WLR_CEF_HELPER'], '/t/debug/wlr-cef-helper')
        self.assertEqual(env['WLR_VIDEO_HWDEC_BIN'], '/t/debug/wlr-video-hwdec')

    def test_audio_unit_command_isolates_the_server(self):
        cmd = gate.audio_unit_command(Path('/r'), 42)
        self.assertEqual(cmd[:3], ['systemd-run', '--user', '--collect'])
        self.assertNotIn('--wait', cmd)
        self.assertIn('--unit=wlr-audio-test-42', cmd)
        self.assertEqual(cmd[cmd.index('RuntimeMaxSec=7200') - 1], '-p')
        for assignment in ('XDG_RUNTIME_DIR=/r', 'PIPEWIRE_RUNTIME_DIR=/r',
                           'XDG_CONFIG_HOME=/r/config', 'XDG_STATE_HOME=/r/state'):
            self.assertEqual(cmd[cmd.index(assignment) - 1], '-E')
        unset, = [arg for arg in cmd if arg.startswith('UnsetEnvironment=')]
        self.assertIn('DBUS_SESSION_BUS_ADDRESS', unset.split('=', 1)[1].split())
        self.assertEqual(cmd[-3:-1], ['sh', '-c'])
        self.assertEqual(cmd[-1].splitlines(), [
            'pipewire &',
            'while [ ! -S "$PIPEWIRE_RUNTIME_DIR/pipewire-0" ]; do sleep 0.05; done',
            'wireplumber &',
            'pipewire-pulse &',
            'wait',
        ])

    def test_audio_config_disables_devices_and_dbus(self):
        config = gate.audio_config()
        wp = config['wireplumber/wireplumber.conf.d/90-wlr-audio-test.conf']
        for feature in ('monitor.alsa', 'monitor.bluez', 'monitor.v4l2',
                        'monitor.libcamera', 'support.dbus'):
            self.assertIn(f'{feature} = disabled', wp)
        for name in ('pipewire', 'pipewire-pulse'):
            self.assertIn('support.dbus = false',
                          config[f'pipewire/{name}.conf.d/90-wlr-audio-test.conf'])
        self.assertIn('pulse.cmd.always-sink = false',
                      config['pipewire/pipewire-pulse.conf.d/90-wlr-audio-test.conf'])

    def test_audio_test_env_is_the_contract(self):
        self.assertEqual(gate.audio_test_env(Path('/r'), 42), {
            'PULSE_SERVER': 'unix:/r/pulse/native',
            'WLR_AUDIO_TEST_SINK': 'wlr_audio_test_42',
            'XDG_RUNTIME_DIR': '/r',
            'PIPEWIRE_RUNTIME_DIR': '/r',
        })

    def test_audio_dry_run_plans_unit_sink_tests_and_stop(self):
        stdout = StringIO()
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(stdout):
            with patch.object(gate.tempfile, 'gettempdir', return_value=tmp):
                self.assertEqual(gate.main(['run', '--group', 'audio', '--dry-run']), 0)
            self.assertEqual(list(Path(tmp).iterdir()), [])
        commands = [line for line in stdout.getvalue().splitlines() if line.startswith('+ ')]
        self.assertTrue(commands[0].startswith('+ systemd-run --user '))
        self.assertIn('--unit=wlr-audio-test-', commands[0])
        self.assertTrue(commands[1].startswith('+ pactl --server unix:'))
        self.assertIn('load-module module-null-sink', commands[1])
        nextest, = [line for line in commands if 'cargo nextest run' in line]
        for key in ('PULSE_SERVER', 'WLR_AUDIO_TEST_SINK', 'XDG_RUNTIME_DIR', 'PIPEWIRE_RUNTIME_DIR'):
            self.assertIn(f' {key}=', nextest)
        self.assertIn('--test-threads 1', nextest)
        self.assertTrue(commands[-1].startswith('+ systemctl --user stop wlr-audio-test-'))


class IsolationTest(unittest.TestCase):
    SINK = 'wlr_audio_test_42'
    SINKS = f'42\t{SINK}\tPipeWire\n'
    SOURCES = f'42\t{SINK}.monitor\tPipeWire\n'
    OTHER_DEVICE = '43\talsa_output.pci\tPipeWire\n'

    def test_only_the_expected_socket_sink_and_monitor_are_allowed(self):
        server = 'unix:/r/pulse/native'
        self.assertEqual(gate.isolation_problems(Path('/r'), server, self.SINK,
                                                 self.SINKS, self.SOURCES), [])
        cases = [
            ('unix:/run/user/1000/pulse/native', self.SINKS, self.SOURCES,
             'socket outside the gate directory'),
            ('unix:/r/../x/pulse/native', self.SINKS, self.SOURCES,
             'socket outside the gate directory'),
            ('tcp:localhost', self.SINKS, self.SOURCES, 'socket outside the gate directory'),
            (server, self.SINKS + self.OTHER_DEVICE, self.SOURCES, 'unexpected sink(s)'),
            (server, self.SINKS, self.SOURCES + self.OTHER_DEVICE, 'unexpected source(s)'),
            (server, '', self.SOURCES, 'unexpected sink(s)'),
        ]
        for endpoint, sinks, sources, problem in cases:
            with self.subTest(endpoint=endpoint, problem=problem):
                [issue] = gate.isolation_problems(Path('/r'), endpoint, self.SINK, sinks, sources)
                self.assertIn(problem, issue)

    def test_audio_server_stops_the_unit_on_every_outcome(self):
        for outcome in ('ok', 'test failure', 'extra device', 'external socket', 'startup failure',
                        'socket timeout'):
            with self.subTest(outcome=outcome), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp) / 'server'
                root.mkdir()
                commands = []

                def run(cmd, capture=False, check=True):
                    commands.append(cmd)
                    if cmd[0] == 'systemd-run':
                        if outcome == 'startup failure':
                            raise subprocess.CalledProcessError(1, cmd)
                        if outcome == 'socket timeout':
                            return
                        socket = root / 'pulse' / 'native'
                        socket.parent.mkdir()
                        if outcome == 'external socket':
                            external = Path(tmp) / 'external'
                            external.touch()
                            socket.symlink_to(external)
                        else:
                            socket.touch()
                    if cmd[-3:] == ['list', 'short', 'sinks']:
                        return self.SINKS + (self.OTHER_DEVICE if outcome == 'extra device' else '')
                    if cmd[-3:] == ['list', 'short', 'sources']:
                        return self.SOURCES

                with patch.object(gate.tempfile, 'mkdtemp', return_value=str(root)):
                    def execute():
                        with gate.audio_server(run, False, 42, socket_timeout=0) as env:
                            self.assertEqual(env, gate.audio_test_env(root, 42))
                            if outcome == 'test failure':
                                raise RuntimeError('nextest failed')
                            self.assertEqual(outcome, 'ok', 'refused server reached the tests')

                    if outcome == 'ok':
                        execute()
                    elif outcome == 'test failure':
                        with self.assertRaisesRegex(RuntimeError, 'nextest failed'):
                            execute()
                    elif outcome == 'startup failure':
                        with self.assertRaises(subprocess.CalledProcessError):
                            execute()
                    else:
                        with self.assertRaisesRegex(SystemExit, 'refusing to run'):
                            execute()
                if outcome in ('external socket', 'startup failure', 'socket timeout'):
                    self.assertFalse(any(cmd[0] == 'pactl' for cmd in commands))
                self.assertEqual(commands[-1], ['systemctl', '--user', 'stop', 'wlr-audio-test-42'])
                self.assertFalse(root.exists())


class ListingTest(unittest.TestCase):
    LISTING = {'rust-suites': {
        'wlr-render': {'package-name': 'wlr-render', 'testcases': {
            'particles::tests::a': {'ignored': True, 'filter-match': {'status': 'matches'}},
            'particles::tests::z': {'ignored': True, 'filter-match': {'status': 'mismatch'}}}},
        'wlr-render::offscreen': {'binary-id': 'wlr-render::offscreen', 'testcases': {
            'b': {'ignored': True, 'filter-match': {'status': 'matches'}}}},
    }}

    def test_matches_and_missing(self):
        listed = gate.listed_matches(self.LISTING)
        self.assertEqual(listed, {('wlr-render', 'particles::tests::a'), ('wlr-render', 'b')})
        tests = [ignored('requires Vulkan', name=n) for n in ('a', 'b', 'z')]
        self.assertEqual([m.split(' ')[0] for m in gate.missing_from_listing(tests, listed)],
                         ['wlr-render::z'])

    def test_full_test_name_needs_exactly_one(self):
        out = 'm::tests::x: test\nm::tests::xx: test\nother: bench\n'
        self.assertEqual(gate.full_test_name('bin', 'x', lambda *a, **k: out), 'm::tests::x')
        with self.assertRaises(SystemExit):
            gate.full_test_name('bin', 'y', lambda *a, **k: out)

    def test_verify_lists_cef_and_resolves_kernel_scope_from_bin_target(self):
        audio = ignored('requires WLR_AUDIO_TEST_SINK', name='audio_test', package='wlr-audio')
        cef = ignored('requires CEF', name='cef_test', package='wlr-web')
        scope = ignored('sole operator', '"WLR_MANAGER_SCOPE_FIXTURE"',
                        name='scope_test', package='wlr-app')
        binary = '/target/debug/deps/wallarium-test'
        full_name = 'manager_runtime::owned_scope::tests::scope_test'

        def run(cmd, capture=False):
            self.assertTrue(capture)
            if cmd[2:5] == ['cargo', 'nextest', 'list']:
                self.assertIn('audio_test', cmd[-1])
                self.assertIn('cef_test', cmd[-1])
                return json.dumps({'rust-suites': {test.package: {
                    'package-name': test.package,
                    'testcases': {test.name: {'filter-match': {'status': 'matches'}}},
                } for test in (audio, cef)}})
            if cmd[2:4] == ['cargo', 'test']:
                self.assertIn('--bins', cmd)
                self.assertNotIn('--lib', cmd)
                self.assertEqual(cmd[cmd.index('-p') + 1], 'wlr-app')
                self.assertIn('--no-run', cmd)
                return '\n'.join(
                    json.dumps({'reason': 'compiler-artifact', 'executable': path,
                                'target': {'kind': ['bin']}, 'profile': {'test': is_test}})
                    for path, is_test in [('/target/debug/wallarium', False), (binary, True)]
                )
            self.assertEqual(cmd, [binary, '--list', '--ignored', '--format', 'terse'])
            return f'{full_name}: test\n'

        stdout = StringIO()
        with patch.object(gate, 'scan', return_value=[audio, cef, scope]), \
                patch.object(gate, '_runner', return_value=run), redirect_stdout(stdout):
            self.assertEqual(gate.main(['verify']), 0)
        self.assertIn(f'kernel-scope: {full_name}', stdout.getvalue())
        self.assertIn('verify: 2/2 nextest tests found', stdout.getvalue())


if __name__ == '__main__':
    unittest.main()
