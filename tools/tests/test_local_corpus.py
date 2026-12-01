import importlib.util
import contextlib
import io
import json
import os
from pathlib import Path
import tempfile
import sys
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('local_corpus', Path(__file__).parents[1] / 'local_corpus.py')
corpus = importlib.util.module_from_spec(spec)
spec.loader.exec_module(corpus)


class InventoryTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.limits = dict(metadata_bytes=8192, json_depth=16, depth=4, files=100,
                           max_bytes=100000, timeout=10)
        self.library(self.root)

    def library(self, root, ids=()):
        steamapps = root / 'steamapps'
        (steamapps / 'workshop/content/431960').mkdir(parents=True)
        (steamapps / 'libraryfolders.vdf').write_text('"libraryfolders" {}')
        (steamapps / 'workshop/appworkshop_431960.acf').write_text(
            '"AppWorkshop" { "WorkshopItemsInstalled" {' + ''.join('"' + i + '" {}' for i in ids) + '} }')

    def project(self, ident, kind='scene', root=None, file='scene.json'):
        project = (root or self.root) / 'steamapps/workshop/content/431960' / ident
        project.mkdir()
        (project / 'project.json').write_text(json.dumps({'type': kind, 'file': file}))
        return project

    def run_inventory(self, roots=None):
        return corpus.inventory(roots or [self.root], self.limits)

    def test_complete_denominator_and_no_rendering_claim(self):
        for i, kind in enumerate(('scene', 'video', 'web', 'application', 'other')):
            self.project(str(i), kind)
        bad = self.project('bad')
        (bad / 'project.json').write_text('{')
        self.project('missing').joinpath('project.json').unlink()
        report = self.run_inventory()
        self.assertEqual(report['summary']['entries'], 7)
        self.assertEqual(set(report['summary']['classifications']),
                         {'scene', 'video', 'web', 'application', 'unknown', 'invalid', 'missing'})
        self.assertTrue(report['summary']['hashes_complete'])
        self.assertTrue(all(e['runtime_status'] == 'NOT_RUN' and e['rendering'] == 'UNKNOWN' for e in report['entries']))
        self.assertEqual([e for e in report['entries'] if e['classification'] == 'application'][0]['static_load_status'], 'UNSUPPORTED')

    def test_manifest_only_and_duplicate_roots_ids(self):
        other = self.root / 'other'
        self.library(other, ['missing'])
        self.project('1')
        self.project('1', root=other)
        alias = self.root / 'alias'
        alias.symlink_to(self.root, target_is_directory=True)
        report = self.run_inventory([self.root, alias, other])
        self.assertEqual(len(report['roots']), 2)
        self.assertEqual(len(report['entries']), 3)
        self.assertEqual([e['duplicate_id_count'] for e in report['entries'] if e['workshop_id'] == '1'], [2, 2])
        self.assertEqual(len({e['case_id'] for e in report['entries']}), 3)

    def test_paths_symlinks_fifo_and_budget_are_unknown(self):
        project = self.project('1', file='../escape')
        (project / 'link').symlink_to('/etc/passwd')
        os.mkfifo(project / 'pipe')
        report = self.run_inventory()
        entry = report['entries'][0]
        self.assertEqual(entry['classification'], 'invalid')
        self.assertFalse(entry['content']['complete'])
        self.assertIsNone(entry['content']['sha256'])
        self.limits['max_bytes'] = 1
        self.assertFalse(self.run_inventory()['summary']['hashes_complete'])

    def test_limits_do_not_drop_projects(self):
        self.project('1')
        self.project('2')
        self.limits.update(metadata_bytes=2, max_bytes=1)
        report = self.run_inventory()
        self.assertEqual(report['summary']['entries'], 2)
        self.assertFalse(report['summary']['discovery_complete'])
        self.assertFalse(report['summary']['hashes_complete'])

    def test_json_depth_and_vdf_invalid(self):
        with self.assertRaises(corpus.InventoryError):
            corpus.json_depth(b'[[[[]]]]', 2)
        for data in (b'"x" {', b'"x" "a" "x" "b"', b'}'):
            with self.assertRaises(corpus.InventoryError):
                corpus.vdf(data)

    def test_source_changes_invalidate_provenance(self):
        with patch.object(corpus, 'source_snapshot', side_effect=[{'sha256': 'a'}, {'sha256': 'b'}]):
            self.assertFalse(self.run_inventory()['source_unchanged'])

    def test_stable_order_and_hash_changed_input(self):
        project = self.project('1')
        first = self.run_inventory()
        self.assertEqual(first['entries'], self.run_inventory()['entries'])
        (project / 'asset').write_bytes(b'changed')
        self.assertNotEqual(first['entries'][0]['content']['sha256'], self.run_inventory()['entries'][0]['content']['sha256'])

    def test_ancestor_symlink_cannot_be_read(self):
        alias = self.root / 'alias'
        alias.symlink_to(self.root, target_is_directory=True)
        (self.root / 'data').write_bytes(b'secret')
        with self.assertRaises(OSError):
            corpus.bounded_read(alias / 'data', 100)

    def test_input_changes_during_hash_are_not_complete(self):
        folder = self.root / 'tree'
        folder.mkdir()
        asset = folder / 'asset'
        asset.write_bytes(b'initial')
        scanner = corpus.Scanner(self.limits)
        calls = 0
        def check():
            nonlocal calls
            calls += 1
            if calls == 5:
                asset.write_bytes(b'changed size')
        with patch.object(scanner, 'check', side_effect=check):
            result = scanner.tree(folder)
        self.assertFalse(result['complete'])
        self.assertIsNone(result['sha256'])

    def test_depth_file_limits_and_cancellation_preserve_entries(self):
        project = self.project('1')
        nested = project / 'nested'
        nested.mkdir()
        (nested / 'asset').write_bytes(b'asset')
        self.limits['depth'] = 0
        self.assertFalse(self.run_inventory()['summary']['hashes_complete'])
        self.limits.update(depth=4, files=1)
        self.assertFalse(self.run_inventory()['summary']['hashes_complete'])
        with patch.object(corpus, 'CANCELLED', True):
            report = self.run_inventory()
        self.assertEqual(report['summary']['entries'], 0)
        self.assertTrue(report['summary']['cancelled'])
        self.assertFalse(report['summary']['discovery_complete'])

    def test_vdf_discovers_additional_library_and_reports_missing(self):
        other = self.root / 'other'
        self.library(other)
        self.project('1', root=other)
        (self.root / 'steamapps/libraryfolders.vdf').write_text(
            '\"libraryfolders\" { \"1\" { \"path\" \"' + str(other) + '\" } }')
        self.assertEqual(self.run_inventory()['summary']['entries'], 1)
        (other / 'steamapps/libraryfolders.vdf').unlink()
        self.assertFalse(self.run_inventory()['summary']['discovery_complete'])

    def test_stale_atime_does_not_invalidate_unchanged_content(self):
        project = self.project('1')
        path = project / 'project.json'
        info = path.stat()
        os.utime(path, ns=(1, info.st_mtime_ns))
        data = corpus.bounded_read(path, 8192)
        self.assertEqual(json.loads(data)['type'], 'scene')
        os.utime(path, ns=(1, info.st_mtime_ns))
        self.assertTrue(corpus.Scanner(self.limits).tree(project)['complete'])

    def test_malformed_vdf_shapes_keep_other_library_entries(self):
        self.project('1')
        for name, raw in [('libraryfolders.vdf', '"libraryfolders" "bad"'),
                          ('workshop/appworkshop_431960.acf', '"AppWorkshop" "bad"'),
                          ('workshop/appworkshop_431960.acf', '"AppWorkshop" { "WorkshopItemsInstalled" "bad" }')]:
            path = self.root / 'steamapps' / name
            old = path.read_text()
            path.write_text(raw)
            report = self.run_inventory()
            self.assertEqual(len(report['entries']), 1)
            self.assertFalse(report['summary']['discovery_complete'])
            path.write_text(old)
        with self.assertRaises(corpus.InventoryError):
            corpus.vdf(b'"key" "unterminated')




    def test_unsafe_manifest_id_is_accounted_without_opening_escape(self):
        path = self.root / 'steamapps/workshop/appworkshop_431960.acf'
        path.write_text('"AppWorkshop" { "WorkshopItemsInstalled" { "../escape" {} } }')
        report = self.run_inventory()
        self.assertEqual(report['summary']['entries'], 0)
        self.assertTrue(any(e.get('untrusted_id') == '../escape' for e in report['discovery_errors']))

    def test_presets_remain_in_denominator_without_corruption_claim(self):
        project = self.project('1')
        (project / 'project.json').write_text(json.dumps({'dependency': [123], 'preset': {}, 'file': ''}))
        entry = self.run_inventory()['entries'][0]
        self.assertEqual(entry['classification'], 'invalid')
        self.assertEqual(entry['applicability'], 'UNKNOWN')
        self.assertIn('missing_type', entry['reasons'])
        self.assertEqual({f['field'] for f in entry['features']}, {'dependency', 'preset'})

    def test_nonfinite_or_nonpositive_cli_timeout_is_rejected(self):
        for timeout in ('nan', 'inf', '-inf', '0', '-1'):
            with self.subTest(timeout=timeout), patch.object(sys, 'argv',
                    ['local_corpus.py', 'inventory', '--timeout=' + timeout]), contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as caught:
                    corpus.main()
                self.assertEqual(caught.exception.code, 2)

    def test_malformed_roots_are_errors_and_valid_roots_continue(self):
        self.project('1')
        loop = self.root / 'loop'
        loop.symlink_to(loop)
        report = self.run_inventory(['bad\x00root', loop, self.root])
        self.assertEqual(report['summary']['entries'], 1)
        self.assertFalse(report['summary']['discovery_complete'])
        self.assertEqual(len(report['discovery_errors']), 2)

    def test_metadata_change_between_tree_and_read_invalidates_fingerprint(self):
        project = self.project('1')
        original = corpus.Scanner.tree
        def tree(scanner, root):
            result = original(scanner, root)
            (project / 'project.json').write_text(json.dumps({'type': 'web', 'file': 'index.html'}))
            return result
        with patch.object(corpus.Scanner, 'tree', tree):
            entry = self.run_inventory()['entries'][0]
        self.assertFalse(entry['content']['complete'])
        self.assertIsNone(entry['content']['sha256'])

    def test_metadata_created_after_tree_invalidates_fingerprint(self):
        project = self.project('1')
        metadata = project / 'project.json'
        metadata.unlink()
        original = corpus.Scanner.tree
        def tree(scanner, root):
            result = original(scanner, root)
            metadata.write_text(json.dumps({'type': 'scene', 'file': 'scene.json'}))
            return result
        with patch.object(corpus.Scanner, 'tree', tree):
            entry = self.run_inventory()['entries'][0]
        self.assertFalse(entry['content']['complete'])
        self.assertIsNone(entry['content']['sha256'])

    def test_shared_hash_failure_changes_aggregate_completeness(self):
        self.project('1')
        report = corpus.inventory([self.root], self.limits, self.root / 'missing_shared')
        self.assertTrue(report['summary']['project_hashes_complete'])
        self.assertFalse(report['summary']['shared_assets_complete'])
        self.assertFalse(report['summary']['hashes_complete'])

    def test_project_limit_is_applied_after_deduplication(self):
        self.project('1')
        self.limits['projects'] = 1
        manifest = self.root / 'steamapps/workshop/appworkshop_431960.acf'
        manifest.write_text('"AppWorkshop" { "WorkshopItemsInstalled" { "1" {} } }')
        self.assertTrue(self.run_inventory()['summary']['discovery_complete'])
        self.project('2')
        report = self.run_inventory()
        self.assertFalse(report['summary']['discovery_complete'])
        self.assertEqual(report['summary']['entries'], 1)

    def test_cancelled_empty_root_and_discovery_deadline_are_incomplete(self):
        with patch.object(corpus, 'CANCELLED', True):
            report = self.run_inventory()
        self.assertFalse(report['summary']['inventory_complete'])
        self.limits['timeout'] = 0
        self.assertFalse(self.run_inventory()['summary']['discovery_complete'])

    def test_anchored_directory_swap_and_ancestor_link_never_hash_external(self):
        folder = self.root / 'tree'
        folder.mkdir()
        (folder / 'asset').write_bytes(b'inside')
        outside = self.root / 'outside'
        outside.mkdir()
        (outside / 'asset').write_bytes(b'external secret')
        original = corpus.secure_directory
        swapped = False
        def directory(path):
            nonlocal swapped
            fd = original(path)
            if path == folder and not swapped:
                swapped = True
                folder.rename(self.root / 'retired')
                folder.symlink_to(outside, target_is_directory=True)
            return fd
        original_stat = os.stat
        external_inode = outside.stat().st_ino
        def metadata(path, *args, **kwargs):
            fd = kwargs.get('dir_fd')
            if fd is not None:
                self.assertNotEqual(os.fstat(fd).st_ino, external_inode)
            self.assertFalse(str(path).startswith(str(outside)))
            return original_stat(path, *args, **kwargs)
        with patch.object(corpus, 'secure_directory', side_effect=directory), patch.object(corpus.os, 'stat', side_effect=metadata):
            result = corpus.Scanner(self.limits).tree(folder)
        self.assertFalse(result['complete'])
        self.assertFalse(any(item.get('sha256') == corpus.sha(b'external secret') for item in result['files']))
        alias = self.root / 'alias'
        alias.symlink_to(outside, target_is_directory=True)
        self.assertFalse(corpus.Scanner(self.limits).tree(alias)['complete'])


if __name__ == '__main__':
    unittest.main()
