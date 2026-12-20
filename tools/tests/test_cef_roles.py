"""Pure parts of tools/cef_roles.py and tools/cef_ab.py: no KWin, no CEF."""
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import cef_ab  # noqa: E402
import cef_roles  # noqa: E402


class TraceTests(unittest.TestCase):
    def test_presented_counts_follow_feedback_to_its_surface(self):
        lines = [
            # Before the window: feedback #40 belongs to surface #3 and is answered inside it.
            '[1.0]  -> wl_surface#3.attach(wl_buffer#30, 0, 0)',
            '[1.0]  -> wp_presentation#9.feedback(wl_surface#3, new id wp_presentation_feedback#40)',
            '[1.0]  -> wl_surface#3.commit()',
            'WINDOW',
            '[2.0] wp_presentation_feedback#40.presented(0, 1, 2, 3, 4, 5, 6)',
            '[2.0]  -> wl_surface#7.attach(wl_buffer#31, 0, 0)',
            '[2.0]  -> wp_presentation#9.feedback(wl_surface#7, new id wp_presentation_feedback#40)',
            '[2.0]  -> wl_surface#7.commit()',
            '[2.1] wp_presentation_feedback#40.presented(0, 1, 2, 3, 4, 5, 6)',
            '[2.2]  -> wl_surface#3.attach(wl_buffer#30, 0, 0)',
            '[2.2]  -> wp_presentation#9.feedback(wl_surface#3, new id wp_presentation_feedback#41)',
            '[2.2]  -> wl_surface#3.commit()',
            '[2.3] wp_presentation_feedback#41.discarded()',
            '[2.4]  -> wl_surface#7.attach(wl_buffer#31, 0, 0)',
            '[2.4]  -> wp_presentation#9.feedback(wl_surface#7, new id wp_presentation_feedback#41)',
            '[2.4]  -> wl_surface#7.commit()',
            '[2.5] wp_presentation_feedback#41.presented(0, 1, 2, 3, 4, 5, 6)',
        ]
        text = '\n'.join(lines) + '\n'
        start = text.index('WINDOW')
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp, 'trace.log')
            path.write_text(text)
            rates = cef_ab.trace_rates(path, start, len(text.encode()), 2.0)
        self.assertEqual(rates['surfaces'], {
            'wl_surface#3': {'attach_per_s': 0.5, 'commit_per_s': 0.5, 'presented_per_s': 0.5,
                             'connections': 1},
            'wl_surface#7': {'attach_per_s': 1.0, 'commit_per_s': 1.0, 'presented_per_s': 1.0,
                             'connections': 1},
        })
        self.assertEqual((rates['attach_per_s'], rates['commit_per_s'], rates['presented_per_s']),
                         (1.5, 1.5, 1.5))


    def test_one_surface_id_on_two_connections_is_counted_once_and_marked(self):
        # Two connections of one engine each create wl_surface#15: their lines carry no
        # connection, so the entry sums both surfaces and says so.
        lines = [
            '[1.0]  -> wl_compositor#3.create_surface(new id wl_surface#15)',
            'creating background (profile kwin[1.0]  -> wl_compositor#3.create_surface(new id wl_surface#15)',
            'WINDOW',
            '[2.0]  -> wl_surface#15.attach(wl_buffer#31, 0, 0)',
            '[2.0]  -> wl_surface#15.attach(wl_buffer#31, 0, 0)',
            '[2.0]  -> wp_presentation#14.feedback(wl_surface#15, new id wp_presentation_feedback#52)',
            '[2.0]  -> wp_presentation#14.feedback(wl_surface#15, new id wp_presentation_feedback#52)',
            '[2.1] wp_presentation_feedback#52.presented(0, 1, 2, 3, 4, 5, 6)',
            '[2.1] wp_presentation_feedback#52.presented(0, 1, 2, 3, 4, 5, 6)',
        ]
        text = '\n'.join(lines) + '\n'
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp, 'trace.log')
            path.write_text(text)
            rates = cef_ab.trace_rates(path, text.index('WINDOW'), len(text.encode()), 1.0)
        self.assertEqual(rates['surfaces'], {'wl_surface#15': {
            'attach_per_s': 2.0, 'commit_per_s': 0, 'presented_per_s': 2.0, 'connections': 2}})

class WindowTests(unittest.TestCase):
    @staticmethod
    def log(*events):
        lines = ['[1.0]  -> wl_surface#3.attach(wl_buffer#30, 0, 0)',
                 '{"schema":1,"event":"native-measurement","status":"UNKNOWN"}']
        for event in events:
            lines += [json.dumps(event), '[2.0]  -> wl_surface#3.commit()']
        return '\n'.join(lines) + '\n'

    @staticmethod
    def event(phase, status='UNVERIFIED_REQUIRE_EXTERNAL_BINDING', first_fault=None):
        event = {'schema': 1, 'event': 'shared-mirror-measurement', 'phase': phase,
                 'status': status, 'loss': {'first_fault': first_fault, 'fault_count': 0}}
        if phase == 'end':
            event['window'] = {'start_ns': 10, 'end_ns': 2_000_000_010, 'span_ns': 2_000_000_000,
                               'outputs': [{'index': 0, 'presented': 60, 'per_s': 30.0},
                                           {'index': 1, 'presented': 58, 'per_s': 29.0}]}
        return event

    def read(self, text):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp, 'Virtual-0+Virtual-1.log')
            path.write_text(text)
            return cef_ab.engine_window(path)

    def test_engine_window_is_read_between_trace_lines(self):
        self.assertIsNone(self.read(self.log(self.event('start'))), 'no end phase yet')
        window = self.read(self.log(self.event('start'), self.event('end'),
                                    self.event('retired', 'UNKNOWN', 'RetirementUnconfirmed')))
        self.assertEqual(window, {
            'status': 'UNVERIFIED_REQUIRE_EXTERNAL_BINDING', 'span_s': 2.0,
            'outputs': [{'index': 0, 'presented': 60, 'per_s': 30.0},
                        {'index': 1, 'presented': 58, 'per_s': 29.0}]})
        fps = cef_roles.instance_fps({'presented_per_s': 61.0, 'surfaces': {}},
                                     ['Virtual-0', 'Virtual-1'], (window, None))
        self.assertEqual(fps['outputs'], {
            'Virtual-0': {'index': 0, 'presented': 60, 'presented_per_s': 30.0},
            'Virtual-1': {'index': 1, 'presented': 58, 'presented_per_s': 29.0}})
        self.assertEqual((fps['engine_presented_per_s'], fps['trace_presented_per_s']),
                         (59.0, 61.0))
        self.assertEqual(fps['engine_window'],
                         {'status': 'UNVERIFIED_REQUIRE_EXTERNAL_BINDING', 'span_s': 2.0})

    def test_unknown_engine_window_names_its_first_fault(self):
        with self.assertRaisesRegex(ValueError, 'ShortSpan'):
            self.read(self.log(self.event('end', 'UNKNOWN', 'ShortSpan')))
        fps = cef_roles.instance_fps({'presented_per_s': 61.0, 'surfaces': {}},
                                     ['Virtual-0'], (None, 'no end phase reported'))
        self.assertNotIn('outputs', fps)
        self.assertEqual(fps['engine_window'], {'failure': 'no end phase reported'})


class PmonTests(unittest.TestCase):
    def test_pmon_columns_by_header_and_dashes_are_zero(self):
        text = '\n'.join([
            '# gpu         pid   type     sm    mem    enc    dec    jpg    ofa     fb   ccpm    command',
            '# Idx           #    C/G      %      %      %      %      %      %     MB     MB    name',
            '    0       3779     G      4      1      -      -      -      -    170      0    niri',
            '    0       4088   C+G      -      -      -      -      -      -     95      0    wlr cef',
            '# gpu         pid   type     sm    mem    enc    dec    jpg    ofa     fb   ccpm    command',
            '# Idx           #    C/G      %      %      %      %      %      %     MB     MB    name',
            '    0       3779     G      8      3      -      -      -      -    172      0    niri',
            '    0       4088   C+G     12      -      -      -      -      -     97      0    wlr cef',
            '    0          -     -      -      -      -      -      -      -      -      -    -',
        ]) + '\n'
        rows = cef_ab.parse_pmon(text)
        self.assertEqual(rows, {
            3779: [{'sm_pct': 4.0, 'mem_pct': 1.0, 'fb_mib': 170.0},
                   {'sm_pct': 8.0, 'mem_pct': 3.0, 'fb_mib': 172.0}],
            4088: [{'sm_pct': 0.0, 'mem_pct': 0.0, 'fb_mib': 95.0},
                   {'sm_pct': 12.0, 'mem_pct': 0.0, 'fb_mib': 97.0}],
        })
        medians = cef_ab.pmon_medians(rows, [4088, 1])
        self.assertEqual(medians, {4088: {'sm_pct': 6.0, 'mem_pct': 0.0, 'fb_mib': 96.0,
                                          'samples': 2}})


class ScopeTests(unittest.TestCase):
    def test_browser_scope_is_the_last_cgroup_component(self):
        unit = 'wlr-web-' + '0123456789abcdef' * 2 + '.scope'
        self.assertEqual(cef_roles.browser_scope(
            f'0::/user.slice/user-1000.slice/user@1000.service/app.slice/{unit}\n'), unit)
        self.assertIsNone(cef_roles.browser_scope(
            '0::/user.slice/user-1000.slice/user@1000.service/app.slice/kitty-1.scope\n'))
        self.assertIsNone(cef_roles.browser_scope(
            f'0::/user.slice/user@1000.service/app.slice/{unit}/inner\n'))
        self.assertIsNone(cef_roles.browser_scope(
            '0::/user.slice/user@1000.service/app.slice/wlr-web-0123.scope\n'))


class ArgvTests(unittest.TestCase):
    def test_shared_scenarios_start_one_mirror_background_engine(self):
        bindir, project, runtime = Path('/b'), Path('/p'), Path('/rt')
        outputs = ['Virtual-0', 'Virtual-1']
        for name in ('shared-same', 'shared-different'):
            groups = cef_roles.engine_groups(name, outputs)
            self.assertEqual(groups, [outputs])
            argv = cef_ab.engine_argv(bindir, project, groups[0], 60, runtime, shared=True)
            self.assertEqual(argv, [
                '/b/wallarium', 'mirror-background', '/p', '--screen', 'Virtual-0@30',
                '--screen', 'Virtual-1@30', '--duration', '60', '--mute',
                '--presentation-mode', 'source', '--web-helper', '/b/wlr-cef-helper',
                '--web-runtime', '/rt'])
        self.assertEqual(cef_roles.engine_groups('same', outputs), [['Virtual-0'], ['Virtual-1']])
        self.assertEqual(cef_roles.engine_groups('shared-one', ['Virtual-0']), [['Virtual-0']])
        self.assertTrue(cef_roles.SCENARIOS['shared-one']['shared'])
        self.assertEqual(
            cef_ab.engine_argv(bindir, project, ['Virtual-0'], 60, runtime, shared=True)[1:5],
            ['mirror-background', '/p', '--screen', 'Virtual-0@30'],
            'a shared scenario on one output is still one Shared source')
        self.assertFalse(cef_roles.SCENARIOS['one']['shared'])
        self.assertEqual(cef_roles.engine_groups('one', ['Virtual-0']), [['Virtual-0']])
        with self.assertRaises(ValueError):
            cef_ab.engine_argv(bindir, project, outputs, 60, runtime, shared=False)
        argv = cef_ab.engine_argv(bindir, project, ['Virtual-0'], 60, runtime, shared=False)
        self.assertEqual(argv, [
            '/b/wallarium', 'background', '/p', '--monitor', 'Virtual-0', '--duration', '60',
            '--fps', '30', '--mute', '--presentation-mode', 'source',
            '--web-helper', '/b/wlr-cef-helper', '--web-runtime', '/rt'])


    def test_shared_engine_gets_the_measurement_window_and_binding(self):
        bindir, project, runtime = Path('/b'), Path('/p'), Path('/rt')
        binding = 'a' * 64
        argv = cef_ab.engine_argv(bindir, project, ['Virtual-0', 'Virtual-1'], 60, runtime,
                                  shared=True, measurement=(5_000, 9_000, binding))
        self.assertEqual(argv, [
            '/b/wallarium', 'mirror-background', '/p', '--screen', 'Virtual-0@30',
            '--screen', 'Virtual-1@30', '--duration', '60', '--measurement', '5000:9000',
            '--measurement-source-binding', binding, '--mute', '--presentation-mode', 'source',
            '--web-helper', '/b/wlr-cef-helper', '--web-runtime', '/rt'])
        background = cef_ab.engine_argv(bindir, project, ['Virtual-0'], 60, runtime, shared=False)
        self.assertNotIn('--measurement', background)
        with self.assertRaises(ValueError):
            cef_ab.engine_argv(bindir, project, ['Virtual-0'], 60, runtime, shared=False,
                               measurement=(5_000, 9_000, binding))


def result(cpu, pss, sm, presented):
    roles = {'browser': {'cpu_pct': cpu, 'pss_mib_median': pss, 'gpu': {'sm_pct': sm}},
             'renderer': {'cpu_pct': 2 * cpu, 'pss_mib_median': 2 * pss, 'gpu': {}}}
    return {'scenario': 'x', 'sum': {'roles': roles, 'total': {
        'cpu_pct': 3 * cpu, 'pss_mib_median': 3 * pss, 'gpu': {'sm_pct': sm}}},
            'instances': [{'output': 'Virtual-0,Virtual-1', 'fps': {'surfaces': {
                f'wl_surface#{3 + i}': {'presented_per_s': p} for i, p in enumerate(presented)}}}]}


class CompareTests(unittest.TestCase):
    def test_ratios_use_the_median_of_repeats(self):
        with tempfile.TemporaryDirectory() as temp:
            dirs = []
            for name, value in [('b1', result(10, 100, 4, [20])), ('t1', result(10, 100, 4, [20, 18])),
                                ('b2', result(20, 300, 8, [22])), ('t2', result(12, 110, 6, [19, 21])),
                                ('b3', result(30, 200, 6, [18])), ('t3', result(99, 120, 2, [20, 20]))]:
                Path(temp, name).mkdir()
                Path(temp, name, 'result.json').write_text(json.dumps(value))
                dirs.append(Path(temp, name))
            report = cef_roles.compare([(dirs[0], dirs[1]), (dirs[2], dirs[3]), (dirs[4], dirs[5])])
        browser = report['roles']['browser']
        self.assertEqual((browser['base']['cpu_pct'], browser['test']['cpu_pct']), (20, 12))
        self.assertAlmostEqual(browser['cpu_ratio'], 0.6)
        self.assertAlmostEqual(browser['pss_ratio'], 110 / 200)
        self.assertAlmostEqual(browser['gpu_sm_ratio'], 4 / 6)
        self.assertNotIn('gpu_sm_ratio', report['roles']['renderer'])
        self.assertAlmostEqual(report['total']['cpu_ratio'], 36 / 60)
        self.assertEqual(report['presented']['base_median_per_s'], 20)
        self.assertEqual(report['presented']['ratio'], {
            'Virtual-0,Virtual-1/wl_surface#3': 1.0, 'Virtual-0,Virtual-1/wl_surface#4': 1.0})
        self.assertEqual(report['presented']['mean_of_surfaces'], {})

    def test_surfaces_sharing_an_id_get_a_mean_and_no_ratio(self):
        with tempfile.TemporaryDirectory() as temp:
            base, test = Path(temp, 'base'), Path(temp, 'test')
            shared = result(10, 100, 4, [42])
            shared['instances'][0]['fps']['surfaces']['wl_surface#3']['connections'] = 2
            for path, value in ((base, result(10, 100, 4, [21])), (test, shared)):
                path.mkdir()
                Path(path, 'result.json').write_text(json.dumps(value))
            presented = cef_roles.compare([(base, test)])['presented']
        key = 'Virtual-0,Virtual-1/wl_surface#3'
        self.assertEqual(presented['test_per_s'], {})
        self.assertEqual(presented['mean_of_surfaces'], {key: {'mean_per_s': 21, 'surfaces': 2}})
        self.assertEqual(presented['ratio'], {key: None})
        self.assertEqual(presented['ratio_reason'], {key: 'connections share ids'})


    def test_output_ratios_use_engine_window_rates(self):
        with tempfile.TemporaryDirectory() as temp:
            base, test = Path(temp, 'base'), Path(temp, 'test')
            one = result(10, 100, 4, [99])
            one['instances'][0]['output'] = 'Virtual-0'
            one['instances'][0]['fps']['outputs'] = {
                'Virtual-0': {'index': 0, 'presented': 600, 'presented_per_s': 30.0}}
            same = result(10, 100, 4, [99])
            same['instances'][0]['fps']['surfaces']['wl_surface#3']['connections'] = 2
            same['instances'][0]['fps']['outputs'] = {
                'Virtual-0': {'index': 0, 'presented': 570, 'presented_per_s': 28.5},
                'Virtual-1': {'index': 1, 'presented': 600, 'presented_per_s': 30.0}}
            for path, value in ((base, one), (test, same)):
                path.mkdir()
                Path(path, 'result.json').write_text(json.dumps(value))
            presented = cef_roles.compare([(base, test)])['presented']
        self.assertEqual(presented['base_median_per_s'], 30.0)
        self.assertEqual(presented['ratio'], {'Virtual-0,Virtual-1/Virtual-0': 0.95,
                                              'Virtual-0,Virtual-1/Virtual-1': 1.0})
        self.assertEqual(presented['mean_of_surfaces'], {}, 'the trace is not read for outputs')

    def test_engine_and_trace_rates_are_not_compared(self):
        with tempfile.TemporaryDirectory() as temp:
            base, test = Path(temp, 'base'), Path(temp, 'test')
            one = result(10, 100, 4, [30])
            one['instances'][0]['output'] = 'Virtual-0'
            same = result(10, 100, 4, [99])
            same['instances'][0]['fps']['outputs'] = {
                'Virtual-0': {'index': 0, 'presented': 600, 'presented_per_s': 30.0}}
            for path, value in ((base, one), (test, same)):
                path.mkdir()
                Path(path, 'result.json').write_text(json.dumps(value))
            presented = cef_roles.compare([(base, test)])['presented']
        key = 'Virtual-0,Virtual-1/Virtual-0'
        self.assertEqual(presented['base_sources'], ['trace'])
        self.assertEqual(presented['test_per_s'], {key: 30.0})
        self.assertEqual(presented['ratio'], {key: None})
        self.assertEqual(presented['ratio_reason'],
                         {key: 'base from trace, test from engine window'})


if __name__ == '__main__':
    unittest.main()
