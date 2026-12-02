"""tools/ignored_gate.py: scanning, classification, filters and commands, without cargo."""
import importlib.util
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
import sys
import unittest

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
        self.assertEqual(ignored('sole operator', '"WLR_MANAGER_SCOPE_FIXTURE"').group, 'kernel-scope')

    def test_skipped_groups(self):
        self.cases('helper', ['owned subprocess helper', 'run by x in a child process'])
        self.cases('cef', ['requires explicit CEF135 helper/runtime',
                           'coordinated DEBUG helper native slot',
                           'requires explicit WLR_WEB_CHROMIUM and Linux browser sandbox'])
        self.cases('audio', ['requires owned Pulse sink', 'requires WLR_AUDIO_MONITOR_RUNTIME=1'])
        self.cases('desktop', ['needs a running X server', 'needs a running Wayland compositor'])
        self.cases('measurement', ['timing benchmark; run in release', 'measurement, prints timings'])
        self.cases('never-run', ['coordinated slot; source-only until ENV'])
        self.cases('local-content', ['reads the Steam workshop corpus (WLR_CORPUS_ROOT)',
                                     'requires private accepted receipt'])
        self.cases('appointment', ['Root/ENV GPU appointment only',
                                   'requires matched WLR_SHADER_WORKER and fresh WLR_X_EVIDENCE',
                                   'ENV-only: exact worker procfd/SHA',
                                   'ENV only: first-party WAV -> worker',
                                   'requires Vulkan and WLR_RENDER_PIXEL_BASELINE'])
        self.assertEqual(ignored('explicit Vulkan gate', '"WLR_CAM03_OUTPUT"').group, 'appointment')
        self.assertEqual(ignored('odd oracle', path='crates/wlr-web/tests/cef_pointer.rs').group, 'cef')
        self.assertEqual(ignored('something new').group, 'unclassified')

    def test_ffmpeg_group(self):
        self.cases('ffmpeg', ['requires installed FFmpeg and Vulkan; production CLI VFR pixel oracle',
                              'needs offscreen Vulkan and ffmpeg',
                              'requires system FFmpeg with libx264, CPU only',
                              'requires ffprobe to inspect a synthetic video'])
        self.cases('vaapi', ['requires FFmpeg with libx264 and VA-API H.264 decode'])
        self.cases('gpu', ['requires FFmpeg with libx264, a VA-API shim build and Vulkan DMA-BUF import'])
        self.cases('appointment', ['ENV-only bounded FFmpeg + Vulkan appointment',
                                   'requires FFmpeg and fresh WLR_X_EVIDENCE'])
        self.cases('audio', ['requires owned Pulse sink and FFmpeg'])

    def test_shader_is_not_sha(self):
        self.assertEqual(ignored('requires matched WLR_SHADER_WORKER and Vulkan').group,
                         'gpu-shader-worker')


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
        with redirect_stdout(stdout):
            self.assertEqual(gate.main(['run', '--dry-run']), 0)
        commands = [line for line in stdout.getvalue().splitlines() if line.startswith('+ ')]
        name = 'vaapi_and_cpu_decode_first_video_track_even_when_second_is_default'
        vaapi, = [line for line in commands if name in line]
        self.assertIn('cargo nextest run', vaapi)
        self.assertIn('--run-ignored only', vaapi)
        self.assertIn('package(wlr-video)', vaapi)

    def test_run_group_ffmpeg_plans_one_heavy_nextest(self):
        stdout = StringIO()
        with redirect_stdout(stdout):
            self.assertEqual(gate.main(['run', '--group', 'ffmpeg', '--dry-run']), 0)
        commands = [line for line in stdout.getvalue().splitlines() if line.startswith('+ ')]
        self.assertEqual(len(commands), 1, commands)
        self.assertIn('cargo nextest run', commands[0])
        self.assertIn('tools/heavy.sh --exclusive', commands[0])
        self.assertIn('--run-ignored only', commands[0])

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


if __name__ == '__main__':
    unittest.main()
