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

    def crate(self, name, files=(), license="MIT", source="registry", repository=None):
        root = self.dir / name
        for path, text in dict(files).items():
            (root / path).parent.mkdir(parents=True, exist_ok=True)
            (root / path).write_text(text)
        return {"id": name, "name": name, "version": "1.0.0", "license": license, "license_file": None,
                "source": source, "repository": repository, "authors": ["Ann <ann@example.org>"],
                "manifest_path": str(root / "Cargo.toml")}

    def render(self, *packages, notices=None):
        return crate_licenses.render(packages, self.texts, notices or {}, self.dir / "notices")

    def test_linked_crates_are_taken_vendored_ones_included_and_ours_are_not(self):
        packages = [self.crate("used"), self.crate("optional"), self.crate("own", source=None),
                    self.crate("vendored", source=None)]
        tree = "own v1.0.0 (/src/crates/own)\nused v1.0.0\n\nvendored v1.0.0 (/src/vendor/vendored)\nused v1.0.0\n"
        linked = crate_licenses.linked_crates(tree, packages, ["own"])
        self.assertEqual([p["name"] for p in linked], ["used", "vendored"])

    def test_texts_are_shared_and_bundled_code_is_included(self):
        text = self.render(self.crate("a", {"LICENSE-MIT": "same\n"}),
                           self.crate("b", {"COPYING": "same", "engine/LICENSE": "engine text"}))
        self.assertEqual((text.count("same"), text.count("engine text")), (1, 1))
        self.assertIn("a 1.0.0 (MIT): LICENSE-MIT\nb 1.0.0 (MIT): COPYING\n", text)
        self.assertNotIn(str(self.dir), text)

    def test_a_crate_without_a_text_gets_the_standard_one_or_stops_the_build(self):
        text = self.render(self.crate("bare", license="Zed-1.0 OR MIT"))
        self.assertIn("MIT applies; copyright Ann\n", text)
        self.assertIn("standard MIT", text)
        with self.assertRaises(SystemExit):
            self.render(self.crate("unknown", license="Zed-1.0"))

    def test_bundled_code_does_not_stand_for_the_licence_of_the_crate(self):
        home = "https://example.org/ann/script"
        text = self.render(self.crate("script", {"LICENSE": "text of Ann"}, repository=home + ".git"),
                           self.crate("script-sys", {"engine/LICENSE": "engine text"}, repository=home + "/tree/sys"))
        self.assertIn("script-sys 1.0.0 (MIT): no text in the crate, LICENSE of script, from the same", text)
        self.assertEqual((text.count("text of Ann"), text.count("engine text")), (1, 1))

    def test_a_source_that_refers_to_a_missing_licence_file_stops_the_build(self):
        header = "// governed by a BSD-style license, see the LICENSE.other file.\n"
        crate = self.crate("taken", {"LICENSE-MIT": "mit", "src/lib.rs": header})
        with self.assertRaisesRegex(SystemExit, "src/lib.rs refers to LICENSE.other"):
            self.render(crate)
        (self.dir / "notices/other").mkdir(parents=True)
        (self.dir / "notices/other/LICENSE.other").write_text("other text\n")
        notices = {("taken", "1.0.0"): ("other/LICENSE.other", "parts of other")}
        text = self.render(crate, notices=notices)
        self.assertIn("taken 1.0.0 (MIT): parts of other\n", text)
        self.assertIn("other text", text)
        with self.assertRaisesRegex(SystemExit, "not linked"):
            self.render(self.crate("bare"), notices=notices)

    def test_the_two_files_of_a_dual_licence_and_urls_are_not_missing(self):
        source = "// See LICENSE-APACHE or LICENSE-MIT, https://example.org/LICENSE.html\n"
        self.render(self.crate("dual", {"src/lib.rs": source}, license="MIT OR Apache-2.0"))


if __name__ == "__main__":
    unittest.main()
