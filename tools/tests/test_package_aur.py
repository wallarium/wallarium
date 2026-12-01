"""aur-bin-update: the version and SHA-256 of a release archive in packaging/aur/wallarium-bin."""

import hashlib
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

TOOLS = Path(__file__).resolve().parents[1]
REPO = TOOLS.parent
sys.path.insert(0, str(TOOLS))
import package_aur as aur  # noqa: E402
from package import PackageError  # noqa: E402

PKGDIR = REPO / "packaging/aur/wallarium-bin"


class AurBinUpdate(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir)
        self.pkgdir = self.dir / "wallarium-bin"
        shutil.copytree(PKGDIR, self.pkgdir)

    def archive(self, version, data=b"archive bytes", digest=None):
        path = self.dir / f"wallarium-{version}-x86_64-linux.tar.zst"
        path.write_bytes(data)
        digest = digest or hashlib.sha256(data).hexdigest()
        Path(str(path) + ".sha256").write_text(f"{digest}  {path.name}\n")
        return path, digest

    def test_writes_version_and_sha256_into_pkgbuild_and_srcinfo(self):
        path, digest = self.archive("0.0.2")
        result = aur.update(str(path), str(self.pkgdir))
        self.assertEqual((result["pkgver"], result["pkgrel"], result["sha256"]), ("0.0.2", 1, digest))
        pkgbuild = (self.pkgdir / "PKGBUILD").read_text()
        srcinfo = (self.pkgdir / ".SRCINFO").read_text()
        self.assertIn("\npkgver=0.0.2\n", pkgbuild)
        self.assertIn(f"\n_archive_sha256='{digest}'\n", pkgbuild)
        self.assertIn("\tpkgver = 0.0.2\n", srcinfo)
        self.assertIn(f"\tsha256sums = {digest}\n", srcinfo)
        url = ("wallarium-0.0.2-x86_64-linux.tar.zst::https://github.com/wallarium/wallarium/"
               "releases/download/v0.0.2/wallarium-0.0.2-x86_64-linux.tar.zst")
        self.assertIn(f"\tsource = {url}\n", srcinfo)
        self.assertNotIn("SKIP", pkgbuild)
        self.assertNotIn("example.invalid", pkgbuild)
        done = subprocess.run(["bash", "-n", str(self.pkgdir / "PKGBUILD")], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        # The PKGBUILD evaluates to the same source and checksum as .SRCINFO.
        script = 'source "$1" && printf "%s\\n" "@{source[0]}" "@{sha256sums[0]}"'.replace("@", "$")
        done = subprocess.run(["bash", "-c", script, "pkgbuild", str(self.pkgdir / "PKGBUILD")],
                              capture_output=True, text=True)
        self.assertEqual(done.stdout.splitlines(), [url, digest])

    def test_a_wrong_sha256_file_changes_nothing(self):
        before = {name: (self.pkgdir / name).read_bytes() for name in ("PKGBUILD", ".SRCINFO")}
        path, _ = self.archive("0.0.2", digest="0" * 64)
        with self.assertRaisesRegex(PackageError, "differs"):
            aur.update(str(path), str(self.pkgdir))
        self.assertEqual({name: (self.pkgdir / name).read_bytes() for name in before}, before)

    def test_the_released_pkgbuild_refuses_an_empty_checksum(self):
        pkgbuild = (PKGDIR / "PKGBUILD").read_text()
        # Empty until a release pins it; after that a full SHA-256, never SKIP.
        self.assertRegex(pkgbuild, r"\n_archive_sha256='(|[0-9a-f]{64})'\n")
        self.assertIn('[ -z "${_archive_sha256}" ]', pkgbuild)
        self.assertIn('sha256sums=("@{_archive_sha256}")'.replace("@", "$"), pkgbuild)
        self.assertNotIn("SKIP", pkgbuild)


if __name__ == "__main__":
    unittest.main()
