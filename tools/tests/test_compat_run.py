import contextlib
import io
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1]))
import compat_run as runner

try:
    from PIL import Image, ImageDraw
except ImportError:  # pragma: no cover - the host python ships Pillow
    Image = None


def make_pkg(files):
    names = list(files)
    header = struct.pack('<I', 8) + b'PKGV0001' + struct.pack('<I', len(names))
    body = b''
    for name in names:
        data = files[name]
        encoded = name.encode()
        header += struct.pack('<I', len(encoded)) + encoded + struct.pack('<II', len(body), len(data))
        body += data
    return header + body


class DegradationTests(unittest.TestCase):
    def test_media_stand_in_is_listed_once_and_other_lines_ignored(self):
        line = ('$mediaThumbnail: media integration unavailable; '
                'showing the authored texture util/white in slot 0')
        text = '\n'.join([
            'scene 1280x720, 3 images',
            'content warning: ' + line,
            'content warning: ' + line,
            'content warning: scene.json: user property "x" is not defined; using the scene value',
        ])
        self.assertEqual(runner.degradations(text), [line])
        self.assertEqual(runner.degradations('captured'), [])


class PkgTests(unittest.TestCase):
    def test_index_round_trip(self):
        data = make_pkg({'scene.json': b'{"a":1}', 'x/y.json': b'[]'})
        index = runner.parse_pkg_index(data)
        offset, size = index['scene.json']
        self.assertEqual(data[offset:offset + size], b'{"a":1}')
        self.assertEqual(set(index), {'scene.json', 'x/y.json'})

    def test_rejects_bad_magic_and_out_of_range(self):
        with self.assertRaises(ValueError):
            runner.parse_pkg_index(struct.pack('<I', 4) + b'ABCD' + struct.pack('<I', 0))
        bad = struct.pack('<I', 8) + b'PKGV0001' + struct.pack('<I', 1) + struct.pack('<I', 1) + b'a' + struct.pack('<II', 0, 99)
        with self.assertRaises(ValueError):
            runner.parse_pkg_index(bad)


class SceneFeatureTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.assets = self.root / 'assets'
        (self.assets / 'effects/tint').mkdir(parents=True)
        (self.assets / 'effects/tint/effect.json').write_text('{}')
        self.project = self.root / 'p'
        self.project.mkdir()

    def test_features_from_pkg(self):
        scene = {
            'general': {'bloom': True, 'orthogonalprojection': {'width': 10, 'height': 10}},
            'objects': [
                {'image': 'models/a.json', 'effects': [{'file': 'effects/tint/effect.json'},
                                                       {'file': 'effects/my/effect.json'}]},
                {'particle': 'particles/p.json'},
                {'text': {'value': 'x', 'script': 'export function update(){}'}},
                {'sound': ['a.mp3']},
            ],
        }
        files = {
            'scene.json': json.dumps(scene).encode(),
            'models/a.json': json.dumps({'material': 'materials/a.json', 'puppet': 'models/a.mdl'}).encode(),
            'materials/a.json': json.dumps({'passes': [{'shader': 'custom'}]}).encode(),
            'shaders/custom.frag': b'void main(){}',
            'effects/my/effect.json': b'{}',
            'particles/p.json': json.dumps({'renderer': [{'name': 'rope'}], 'operator': [{'name': 'vortex'}]}).encode(),
        }
        (self.project / 'scene.pkg').write_bytes(make_pkg(files))
        features = runner.scene_features(self.project, self.assets)
        self.assertEqual(features['objects'], {'image': 1, 'particle': 1, 'text': 1, 'sound': 1})
        self.assertEqual(features['effects'], {'tint': 1, 'my': 1})
        self.assertEqual(features['custom_effects'], ['my'])
        self.assertEqual(features['custom_shaders'], ['custom'])
        self.assertEqual(features['puppet'], 1)
        self.assertEqual(features['scripts'], 1)
        self.assertTrue(features['bloom'])
        self.assertFalse(features['perspective_camera'])
        self.assertEqual(features['particle'], {'renderer:rope': 1, 'operator:vortex': 1})

    def test_rejects_parent_paths(self):
        files = runner.ProjectFiles(self.project, self.assets)
        self.assertIsNone(files.read('../assets/effects/tint/effect.json'))


class ClassificationTests(unittest.TestCase):
    def test_error_reason_takes_innermost_cause(self):
        text = 'adapter: x\nError: loading wallpaper scene\n\nCaused by:\n    effects/a/effect.json: unsupported capability: image effect\n'
        self.assertEqual(runner.error_reason(text), 'effects/a/effect.json: unsupported capability: image effect')
        self.assertTrue(runner.error_reason("thread 'main' panicked at src/x.rs:1:2:\nboom").startswith('panic:'))

    def test_classify_exit(self):
        self.assertIsNone(runner.classify_exit({'timeout': False, 'rc': 0}, ''))
        self.assertEqual(runner.classify_exit({'timeout': True, 'rc': -15}, ''), 'TIMEOUT')
        self.assertEqual(runner.classify_exit({'timeout': False, 'rc': -11}, ''), 'CRASH')
        self.assertEqual(runner.classify_exit({'timeout': False, 'rc': 101}, "panicked at"), 'CRASH')
        self.assertEqual(runner.classify_exit({'timeout': False, 'rc': 1}, 'x: unsupported capability: y'), 'REFUSED')
        self.assertEqual(runner.classify_exit({'timeout': False, 'rc': 1}, 'Error: asset not found'), 'ERROR')

    def test_auto_class(self):
        blank = {'luma_std': 0.0, 'colors': 1}
        busy = {'luma_std': 30.0, 'colors': 900}
        ok = {'class': None}
        self.assertEqual(runner.auto_class({'inspect': {'class': 'REFUSED', 'reason': 'r'}})[0], 'REFUSED')
        self.assertEqual(runner.auto_class({'inspect': ok, 'captures': [{'class': None, 'stats': blank}]})[0], 'BLANK')
        self.assertEqual(runner.auto_class({'inspect': ok, 'captures': [{'class': None, 'stats': busy}]})[0], 'RENDERED')
        self.assertEqual(runner.auto_class({'inspect': ok, 'captures': [
            {'class': None, 'stats': busy}, {'class': 'TIMEOUT', 'reason': ''}]})[0], 'TIMEOUT')

    def test_luma_threshold_is_unchanged(self):
        cases = [
            (1.49, [1.4, 1.4, 1.4], 50, True),
            (1.5, [1.4, 1.4, 1.4], 50, False),
            (0.9, [0.1, 0.2, 11.0], 50, False),
            (40.0, [40.0, 40.0, 40.0], 2, True),
        ]
        for luma_std, channel_std, colors, blank in cases:
            stats = {'luma_std': luma_std, 'channel_std': channel_std, 'colors': colors}
            with self.subTest(stats=stats):
                self.assertEqual(runner.is_blank(stats), blank)
        self.assertEqual(runner.BLANK_STD, 1.5)

    def test_build_args_scene_capture_with_dependency(self):
        opts = runner.parse_args(['run', '--out', '/tmp/x', '--release', '/r', '--assets', '/a'])
        project = {'id': '2', 'path': '/w/2', 'dependency': '1'}
        args = runner.build_args(opts.binary, 'capture', project, 'scene', opts, '0', '/o.png', {'1': {'path': '/w/1'}})
        self.assertEqual(args[:3], ['/r/wallarium', 'capture', '/w/2'])
        self.assertIn('/r/wlr-shader-worker', args)
        self.assertIn('/r/wlr-script-worker', args)
        self.assertEqual(args[-2:], ['--dependency', '1=/w/1'])

    def test_discover_marks_presets(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for pid, data in {'1': {'type': 'Web', 'title': 'base'}, '2': {'dependency': '1', 'title': 'p'}}.items():
                (root / pid).mkdir()
                (root / pid / 'project.json').write_text(json.dumps(data))
            projects = runner.discover(root)
            by_id = {p['id']: p for p in projects}
            self.assertEqual(by_id['1']['type'], 'web')
            self.assertEqual(by_id['2']['type'], 'preset')
            self.assertEqual(runner.effective_type(by_id['2'], by_id), 'web')


@unittest.skipIf(Image is None, 'Pillow unavailable')
class BlankFrameTests(unittest.TestCase):
    def frame_stats(self, image):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'frame.png'
            image.save(path)
            return runner.frame_stats(path)

    def test_thin_saturated_lines_on_black_are_not_blank(self):
        image = Image.new('RGB', (1920, 1080), (0, 0, 0))
        draw = ImageDraw.Draw(image)
        draw.line((0, 0, 1919, 1079), fill=(0, 0, 255), width=1)
        draw.line((0, 1079, 1919, 0), fill=(0, 0, 255), width=1)
        stats = self.frame_stats(image)

        self.assertLess(stats['luma_std'], runner.BLANK_STD)
        self.assertGreater(stats['colors'], 2)
        self.assertFalse(runner.is_blank(stats))
        record = {'inspect': {'class': None}, 'captures': [{'class': None, 'stats': stats}]}
        self.assertEqual(runner.auto_class(record)[0], 'RENDERED')

    def test_uniform_frame_is_blank(self):
        for color in ((40, 40, 40), (0, 0, 255)):
            with self.subTest(color=color):
                stats = self.frame_stats(Image.new('RGB', (160, 90), color))
                self.assertTrue(runner.is_blank(stats))
                record = {'inspect': {'class': None}, 'captures': [{'class': None, 'stats': stats}]}
                self.assertEqual(runner.auto_class(record)[0], 'BLANK')


class TimelineTests(unittest.TestCase):
    BUSY = {'mean': [120.0, 120.0, 120.0], 'luma_std': 30.0, 'colors': 900}

    def frames(self, stats, diffs):
        return [{'time': str(i), 'stats': st, 'diff_prev': d} for i, (st, d) in enumerate(zip(stats, diffs))]

    def test_parse_timeline_sorts_dedupes_and_bounds(self):
        self.assertEqual(runner.parse_timeline('10, 0,2.5,0.0,30'), ['0', '2.5', '10', '30'])
        for bad in ('0', '0,x', '0,-1', '0,601', ','.join(str(i) for i in range(9))):
            with self.assertRaises(runner.argparse.ArgumentTypeError, msg=bad):
                runner.parse_timeline(bad)
        opts = runner.parse_args(['run', '--out', '/tmp/x', '--timeline', '0,2.5,10'])
        self.assertEqual(opts.timeline, ['0', '2.5', '10'])
        self.assertEqual(runner.parse_args(['run', '--out', '/tmp/x']).timeline, ['0', '2.5', '10', '30'])
        self.assertIsNone(runner.parse_args(['run', '--out', '/tmp/x', '--timeline', 'off']).timeline)

    def test_capture_times_by_kind(self):
        timeline = ['0', '2.5', '10', '30']
        self.assertEqual(runner.capture_times('scene', None), ['0', '2.5'])
        self.assertEqual(runner.capture_times('scene', timeline), timeline)
        self.assertEqual(runner.capture_times('web', None), ['0'])
        self.assertEqual(runner.capture_times('web', timeline), timeline)
        # Web settle is bounded by the engine (120 s): longer points are dropped.
        self.assertEqual(runner.capture_times('web', ['0', '30', '300']), ['0', '30'])
        # Video capture decodes sequentially under a 5 s budget: fixed pair only.
        self.assertEqual(runner.capture_times('video', timeline), ['0', '1'])

    def test_flags_frame_turning_uniform(self):
        blank = {'mean': [0.0, 0.0, 0.0], 'luma_std': 0.0, 'colors': 1}
        flags = runner.timeline_flags(self.frames([self.BUSY, self.BUSY, blank], [None, 5.0, 60.0]), [])
        self.assertTrue(any(f.startswith('became uniform at t=2') for f in flags), flags)

    def test_flags_strong_brightness_drift_only(self):
        # 2676105122 (r2): glow fades without sound, luma ~39 -> ~16.
        bright = {'mean': [1.2, 56.2, 49.3], 'luma_std': 49.2, 'colors': 1933}
        dark = {'mean': [0.6, 22.3, 19.6], 'luma_std': 20.9, 'colors': 703}
        flags = runner.timeline_flags(self.frames([bright, dark], [None, 21.5]), ['particles'])
        self.assertEqual(len(flags), 1)
        self.assertIn('darker', flags[0])
        # 1599437830 (r2): slight change is ordinary animation.
        a = {'mean': [32.3, 42.2, 87.7], 'luma_std': 36.3, 'colors': 8029}
        b = {'mean': [34.5, 44.5, 88.8], 'luma_std': 37.8, 'colors': 8272}
        self.assertEqual(runner.timeline_flags(self.frames([a, b], [None, 4.2]), []), [])

    def test_static_is_flagged_only_with_animation_hints(self):
        frames = self.frames([self.BUSY] * 3, [None, 0.0, 0.1])
        self.assertEqual(runner.timeline_flags(frames, []), [])
        flags = runner.timeline_flags(frames, ['particles'])
        self.assertEqual(flags, ['static although animated (particles)'])
        moving = self.frames([self.BUSY] * 3, [None, 0.0, 3.0])
        self.assertEqual(runner.timeline_flags(moving, ['particles']), [])

    def test_animation_hints_and_auto_class_reason(self):
        self.assertEqual(runner.animation_hints('video', {'duration': '10'}), ['video'])
        self.assertEqual(runner.animation_hints('web', {}), [])
        hints = runner.animation_hints('scene', {'objects': {'particle': 1}, 'time_shaders': ['effects/shake'],
                                                 'scripts': 0})
        self.assertEqual(hints, ['particles', 'g_Time shaders: effects/shake'])
        record = {'inspect': {'class': None},
                  'captures': [{'class': None, 'stats': self.BUSY}, {'class': None, 'stats': self.BUSY}],
                  'timeline': {'flags': ['static although animated (particles)']}}
        self.assertEqual(runner.auto_class(record),
                         ('RENDERED', 'timeline: static although animated (particles)'))

    def test_effect_time_shader_detection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            assets = root / 'assets'
            effect = assets / 'effects/shake'
            (effect / 'materials/effects').mkdir(parents=True)
            (effect / 'shaders/effects').mkdir(parents=True)
            (effect / 'effect.json').write_text(json.dumps({'passes': [{'material': 'materials/effects/shake.json'}]}))
            (effect / 'materials/effects/shake.json').write_text(json.dumps({'passes': [{'shader': 'effects/shake'}]}))
            (effect / 'shaders/effects/shake.vert').write_text('uniform float g_Time;')
            (effect / 'shaders/effects/shake.frag').write_text('void main(){}')
            (assets / 'effects/tint').mkdir(parents=True)
            (assets / 'effects/tint/effect.json').write_text(json.dumps({'passes': [{'material': 'materials/t.json'}]}))
            (assets / 'materials').mkdir()
            (assets / 'materials/t.json').write_text(json.dumps({'passes': [{'shader': 'tint'}]}))
            (assets / 'shaders').mkdir()
            (assets / 'shaders/tint.frag').write_text('void main(){}')
            project = root / 'p'
            project.mkdir()
            (project / 'scene.json').write_text(json.dumps({'general': {}, 'objects': [{
                'image': 'models/a.json',
                'effects': [{'file': 'effects/shake/effect.json'}, {'file': 'effects/tint/effect.json'}]}]}))
            features = runner.scene_features(project, assets)
            self.assertEqual(features['time_shaders'], ['effects/shake'])


def gone(pid, wait=5.0):
    """True once `pid` no longer exists or is a zombie (never signalled)."""
    end = time.monotonic() + wait
    while time.monotonic() < end:
        try:
            state = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[0]
        except FileNotFoundError:
            return True
        if state == 'Z':
            return True
        time.sleep(0.05)
    return False


class TotalTimeoutTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        # A loaded machine may not run the child's shell before the deadline
        # passes; the tests prove what happens to a started group, so the
        # child must have recorded both pids before run_limited starts waiting.
        real_popen = subprocess.Popen

        def started_popen(*args, **kwargs):
            proc = real_popen(*args, **kwargs)
            marker = self.root / 'child'
            if str(marker) not in ' '.join(args[0]):
                return proc
            until = time.monotonic() + 30
            while not (marker.exists() and marker.read_text().strip()):
                if proc.poll() is not None or time.monotonic() > until:
                    raise AssertionError('hung child did not record its pids')
                time.sleep(0.01)
            return proc

        patcher = mock.patch.object(runner.subprocess, 'Popen', started_popen)
        patcher.start()
        self.addCleanup(patcher.stop)

    def hung_child(self):
        """A child that also leaves a grandchild in its process group."""
        return ['sh', '-c', f'sleep 60 & echo $! > {self.root}/grandchild; '
                            f'echo $$ > {self.root}/child; wait']

    def pids(self):
        return [int((self.root / name).read_text()) for name in ('child', 'grandchild')]

    def test_deadline_stops_child_group_and_aborts(self):
        log = self.root / 'log'
        start = time.monotonic()
        with self.assertRaises(runner.RunAborted):
            runner.run_limited(self.hung_child(), 60, 0, log, deadline=time.monotonic() + 0.5)
        self.assertLess(time.monotonic() - start, 10)
        for pid in self.pids():
            self.assertTrue(gone(pid), pid)
        self.assertIn('# aborted: total timeout', log.read_text())

    def test_own_timeout_before_deadline_is_a_project_timeout(self):
        result = runner.run_limited(['sleep', '60'], 0.3, 0, self.root / 'log',
                                    deadline=time.monotonic() + 60)
        self.assertTrue(result['timeout'])

    def test_pause_wait_respects_deadline(self):
        flag = self.root / 'PAUSE-HEAVY'
        flag.touch()
        with self.assertRaises(runner.RunAborted), contextlib.redirect_stdout(io.StringIO()):
            runner.wait_if_paused(flag, interval=0.05, deadline=time.monotonic() + 0.2)

    def run_cli(self, fake_project, total='1'):
        out = self.root / 'out'
        projects = [{'id': 'a', 'title': 'A', 'type': 'scene'},
                    {'id': 'b', 'title': 'B', 'type': 'scene'}]
        opts = runner.parse_args(['run', '--out', str(out), '--total-timeout', total,
                                  '--pause-flag', str(self.root / 'no-flag')])
        with mock.patch.object(runner, 'discover', return_value=projects), \
                mock.patch.object(runner, 'effective_type', return_value='scene'), \
                mock.patch.object(runner, 'run_project', side_effect=fake_project), \
                contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()):
            code = runner.command_run(opts)
        return code, out

    def test_total_timeout_marks_run_incomplete_and_exits_nonzero(self):
        def hang(project, by_id, opts):
            runner.run_limited(self.hung_child(), 60, 0, self.root / 'log', opts.deadline)
            self.fail('run_limited must abort')
        code, out = self.run_cli(hang)
        self.assertEqual(code, runner.EXIT_INCOMPLETE)
        for pid in self.pids():
            self.assertTrue(gone(pid), pid)
        status = json.loads((out / runner.STATUS_FILE).read_text())
        self.assertFalse(status['complete'])
        self.assertEqual((status['reason'], status['interrupted'], status['recorded']), ('total timeout', 'a', 0))
        self.assertFalse((out / 'results.jsonl').exists())
        report = io.StringIO()
        with contextlib.redirect_stdout(report):
            runner.command_report(runner.parse_args(['report', '--out', str(out)]))
        self.assertTrue(report.getvalue().startswith('**НЕПОЛНЫЙ ПРОГОН** (total timeout)'))

    def test_sigterm_stops_child_and_marks_incomplete(self):
        def hang(project, by_id, opts):
            timer = threading.Timer(0.5, os.kill, (os.getpid(), runner.signal.SIGTERM))
            timer.start()
            self.addCleanup(timer.cancel)
            runner.run_limited(self.hung_child(), 60, 0, self.root / 'log', opts.deadline)
        code, out = self.run_cli(hang, total='60')
        self.assertEqual(code, runner.EXIT_INCOMPLETE)
        for pid in self.pids():
            self.assertTrue(gone(pid), pid)
        self.assertEqual(json.loads((out / runner.STATUS_FILE).read_text())['reason'], 'SIGTERM')

    def test_finished_run_is_complete(self):
        def quick(project, by_id, opts):
            return {'id': project['id'], 'kind': 'scene', 'class': 'RENDERED', 'reason': ''}
        code, out = self.run_cli(quick, total='60')
        self.assertEqual(code, 0)
        status = json.loads((out / runner.STATUS_FILE).read_text())
        self.assertEqual((status['complete'], status['recorded']), (True, 2))
        self.assertEqual(len(runner.load_results(out / 'results.jsonl')), 2)


@unittest.skipUnless(shutil.which('git'), 'git is not installed')
class PauseFlagTests(unittest.TestCase):
    @staticmethod
    def git(*args, cwd):
        subprocess.run(['git', *args], cwd=cwd, check=True, capture_output=True,
                       env={'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1',
                            'GIT_AUTHOR_NAME': 't', 'GIT_AUTHOR_EMAIL': 't@t',
                            'GIT_COMMITTER_NAME': 't', 'GIT_COMMITTER_EMAIL': 't@t',
                            'PATH': '/usr/bin:/bin'})

    def test_worktree_uses_main_checkout_flag(self):
        with tempfile.TemporaryDirectory() as tmp:
            main = Path(tmp).resolve() / 'main'
            main.mkdir()
            self.git('init', '-q', cwd=main)
            self.git('commit', '-q', '--allow-empty', '-m', 'init', cwd=main)
            tree = main / 'worktrees/wt'
            self.git('worktree', 'add', '-q', '-b', 'agent', str(tree), cwd=main)
            expected = main / 'artifacts/PAUSE-HEAVY'
            self.assertEqual(runner.default_pause_flag(tree), expected)
            self.assertEqual(runner.default_pause_flag(main), expected)

    def test_outside_git_uses_given_root(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertEqual(runner.default_pause_flag(root), root / 'artifacts/PAUSE-HEAVY')

    def test_explicit_flag_wins(self):
        opts = runner.parse_args(['run', '--out', '/tmp/x', '--pause-flag', '/tmp/flag'])
        self.assertEqual(opts.pause_flag, Path('/tmp/flag'))
        opts = runner.parse_args(['run', '--out', '/tmp/x'])
        self.assertEqual(opts.pause_flag, runner.default_pause_flag())


if __name__ == '__main__':
    unittest.main()
