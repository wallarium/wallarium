import copy
import hashlib
import importlib.util
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('harness', Path(__file__).parents[1] / 'harness.py')
harness = importlib.util.module_from_spec(spec)
spec.loader.exec_module(harness)


class CorpusTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        (self.root / 'asset').write_bytes(b'fixture')
        self.case = {'id': 'example', 'kind': 'scene', 'source': 'synthetic',
                     'scenarios': ['load'], 'entrypoint': 'asset',
                     'files': {'asset': hashlib.sha256(b'fixture').hexdigest()}}

    def validate(self, cases, **kwargs):
        return harness.validate_corpus({'schema_version': 1, 'cases': cases}, self.root, **kwargs)

    def test_valid_files(self):
        self.assertEqual(self.validate([self.case], verify_files=True), 1)

    def test_empty_corpus_cannot_claim_coverage(self):
        with self.assertRaises(ValueError):
            self.validate([], require_all=True)

    def test_requires_all_types(self):
        with self.assertRaises(ValueError):
            self.validate([self.case], require_all=True)
        cases = []
        for kind in ('scene', 'video', 'web'):
            case = copy.deepcopy(self.case)
            case.update(id=kind, kind=kind)
            cases.append(case)
        self.assertEqual(self.validate(cases, require_all=True, verify_files=True), 3)

    def test_duplicate_id_rejected(self):
        with self.assertRaises(ValueError):
            self.validate([self.case, self.case])

    def test_changed_or_missing_asset_rejected(self):
        (self.root / 'asset').write_bytes(b'changed')
        with self.assertRaises(ValueError):
            self.validate([self.case], verify_files=True)
        (self.root / 'asset').unlink()
        with self.assertRaises(ValueError):
            self.validate([self.case], verify_files=True)

    def test_paths_cannot_escape(self):
        for path in ('../outside', '/etc/passwd'):
            with self.subTest(path=path), self.assertRaises(ValueError):
                harness.safe_path(self.root, path)
        (self.root / 'escape').symlink_to(self.root.parent, target_is_directory=True)
        with self.assertRaises(ValueError):
            harness.safe_path(self.root, 'escape/file')

    def test_required_metadata(self):
        for key in ('source', 'scenarios', 'files', 'entrypoint', 'kind'):
            case = copy.deepcopy(self.case)
            del case[key]
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.validate([case])

    def test_invalid_hash_rejected(self):
        self.case['files']['asset'] = 'placeholder'
        with self.assertRaises(ValueError):
            self.validate([self.case])

    def test_malformed_structure_rejected(self):
        for data in ([], {}, {'schema_version': 1, 'cases': [None]}):
            with self.subTest(data=data), self.assertRaises(ValueError):
                harness.validate_corpus(data, self.root)
