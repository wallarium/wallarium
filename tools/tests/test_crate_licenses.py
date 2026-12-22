"""crate_licenses.py: which crates are covered, and where their licence texts come from."""

from pathlib import Path
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import crate_licenses  # noqa: E402


class CrateLicenses(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir)
        self.texts = self.dir / "texts"
        self.texts.mkdir()
        (self.texts / "MIT.txt").write_text("standard MIT\n")

    def crate(self, name, files=(), license="MIT", source="registry"):
        root = self.dir / name
        for path, text in dict(files).items():
            (root / path).parent.mkdir(parents=True, exist_ok=True)
            (root / path).write_text(text)
        return {"name": name, "version": "1.0.0", "license": license, "license_file": None, "source": source,
                "authors": ["Ann <ann@example.org>"], "manifest_path": str(root / "Cargo.toml")}

    def test_only_linked_external_crates_are_taken(self):
        packages = [self.crate("used"), self.crate("optional"), self.crate("own", source=None)]
        tree = "own v1.0.0 (/src/own)\nused v1.0.0\n\nused v1.0.0\n"
        self.assertEqual([p["name"] for p in crate_licenses.linked_crates(tree, packages)], ["used"])

    def test_texts_are_shared_and_bundled_code_is_included(self):
        text = crate_licenses.render([self.crate("a", {"LICENSE-MIT": "same\n"}),
                                      self.crate("b", {"COPYING": "same", "engine/LICENSE": "engine text"})], self.texts)
        self.assertEqual((text.count("same"), text.count("engine text")), (1, 1))
        self.assertIn("a 1.0.0 (MIT): LICENSE-MIT\nb 1.0.0 (MIT): COPYING\n", text)
        self.assertNotIn(str(self.dir), text)

    def test_a_crate_without_a_text_gets_the_standard_one_or_stops_the_build(self):
        text = crate_licenses.render([self.crate("bare", license="Zed-1.0 OR MIT")], self.texts)
        self.assertIn("MIT applies; copyright Ann\n", text)
        self.assertIn("standard MIT", text)
        with self.assertRaises(SystemExit):
            crate_licenses.render([self.crate("unknown", license="Zed-1.0")], self.texts)


if __name__ == "__main__":
    unittest.main()
