"""CLI and OS packaging checks for the installers."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

TOOL = Path(__file__).resolve().parents[1] / "package.py"
REPO = TOOL.parents[1]
sys.path.insert(0, str(TOOL.parent))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import package  # noqa: E402
from elf_fixture import elf_with_needed  # noqa: E402
AUR = REPO / "packaging/aur/wallarium-git"
PACKAGE_LIBDIR = "/usr/lib/wallarium"


class InstallRecord(unittest.TestCase):
    def pkgbuild_install_json(self):
        """What `package()` writes to /usr/share/wallarium/install.json for the current checkout."""
        done = subprocess.run(
            ["bash", "-c", 'source "$1" && cd "$2" && _install_json "$3"', "pkgbuild",
             str(AUR / "PKGBUILD"), str(REPO), PACKAGE_LIBDIR],
            capture_output=True, text=True, check=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        return json.loads(done.stdout)

    def test_pkgbuild_writes_the_current_install_schema(self):
        record = self.pkgbuild_install_json()
        self.assertEqual(set(record), {"version", "service_unit", "launcher", "engine", "workers", "cef_runtime"})
        self.assertEqual(record["version"], 2)
        self.assertEqual(record["service_unit"], "wallarium.service")
        self.assertEqual(record["workers"], {
            "shader": f"{PACKAGE_LIBDIR}/bin/wlr-shader-worker",
            "script": f"{PACKAGE_LIBDIR}/bin/wlr-script-worker",
            "cef_helper": f"{PACKAGE_LIBDIR}/bin/wlr-cef-helper",
            "video_hwdec": f"{PACKAGE_LIBDIR}/bin/wlr-video-hwdec"})
        self.assertEqual(record["cef_runtime"], f"{PACKAGE_LIBDIR}/cef158")
        self.assertEqual(record["engine"], f"{PACKAGE_LIBDIR}/bin/wallarium")
        # The package's binaries are the ones install.json names.
        bins = re.search(r"^_bins=\(([^)]*)\)$", (AUR / "PKGBUILD").read_text(), re.M).group(1).split()
        for path in [*record["workers"].values(), record["engine"]]:
            self.assertIn(Path(path).name, bins)


class PackageUpgradeScript(unittest.TestCase):
    """The AUR package guides the user through a service stop and start on upgrade."""

    def run_hook(self, hook, *versions):
        script = 'source "$1" && "$2" "${@:3}"'
        done = subprocess.run(["bash", "-c", script, "install", str(AUR / "wallarium.install"),
                               hook, *versions], capture_output=True, text=True, check=False, timeout=30)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout

    def test_same_stop_then_start_advice_for_every_version_change(self):
        newer = "0.0.1.r9.gbbbbbbbb-1"
        older = "0.0.1.r5.gaaaaaaaa-1"
        advice = self.run_hook("post_upgrade", newer, older)
        self.assertEqual(self.run_hook("post_upgrade", newer, newer), advice)
        self.assertEqual(self.run_hook("post_upgrade", older, newer), advice)
        self.assertLess(advice.index("systemctl --user stop wallarium.service"),
                        advice.index("wallarium-session start"))
        self.assertNotIn("restart", advice.lower())
        self.assertIn("<name>.old-v<N>", advice)
        self.assertIn("~/.config/wallarium/config.toml; the package changes nothing there", advice)
        self.assertNotRegex(advice, r"pre[-]migration|restore[.]sh|rollback[.]sh")

    def test_post_install_advises_stopping_before_upgrade(self):
        advice = self.run_hook("post_install", "0.0.1.r9.gbbbbbbbb-1")
        self.assertIn("Before upgrading", advice)
        self.assertIn("systemctl --user stop wallarium.service", advice)


class AurPackages(unittest.TestCase):
    """wallarium-git builds from source, wallarium-bin repackages the release archive: same files."""

    BIN = REPO / "packaging/aur/wallarium-bin"

    def test_public_urls_and_shared_files(self):
        for folder in (AUR, self.BIN):
            for name in ("PKGBUILD", ".SRCINFO"):
                text = (folder / name).read_text()
                self.assertNotIn("example.invalid", text, f"{folder.name}/{name}")
                self.assertIn("https://github.com/wallarium/wallarium", text, f"{folder.name}/{name}")
        for name in ("install.json.in", "wallarium.install"):
            self.assertEqual((AUR / name).read_bytes(), (self.BIN / name).read_bytes(), name)

    def test_both_packages_install_the_same_binaries(self):
        pattern = r"^_bins=\(([^)]*)\)$"
        bins = [re.search(pattern, (folder / "PKGBUILD").read_text(), re.M).group(1).split()
                for folder in (AUR, self.BIN)]
        self.assertEqual(bins[0], bins[1])


class FfmpegLinkage(unittest.TestCase):
    """No binary links FFmpeg; the VA-API helper loads it at run time (decision
    `video/vaapi-ffmpeg-runtime-load`)."""

    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)

    def binary(self, name, needed, **contents):
        path = Path(self.dir.name) / name
        path.write_bytes(elf_with_needed(needed, **contents))
        return str(path)

    def test_needed_libraries_are_read_from_the_dynamic_section(self):
        path = self.binary("wallarium", ["libpulse.so.0", "libgcc_s.so.1", "libc.so.6"])
        self.assertEqual(package.elf_dynamic(path, "built binary"),
                         (["libpulse.so.0", "libgcc_s.so.1", "libc.so.6"], {}))
        self.assertEqual(package.elf_dynamic(self.binary("static", []), "built binary"), ([], {}))

    def test_required_symbol_versions_are_read_per_library(self):
        versions = {"libm.so.6": ["GLIBC_2.29"], "libc.so.6": ["GLIBC_2.34", "GLIBC_2.39"]}
        path = self.binary("wallarium", ["libm.so.6", "libc.so.6"], versions=versions)
        self.assertEqual(package.elf_dynamic(path, "built binary"), (["libm.so.6", "libc.so.6"], versions))

    def test_symbol_versions_of_a_real_binary_match_readelf(self):
        listed = subprocess.run(["readelf", "-V", "-W", sys.executable], capture_output=True, text=True,
                                check=True, env={"LC_ALL": "C"}).stdout
        expected = {}
        for line in listed.partition(".gnu.version_r")[2].splitlines():
            if found := re.search(r"File: (\S+)", line):
                names = expected.setdefault(found.group(1), [])
            elif found := re.search(r"Name: (\S+)", line):
                names.append(found.group(1))
        self.assertIn("libc.so.6", expected)
        self.assertEqual(package.elf_dynamic(os.path.realpath(sys.executable), "binary")[1], expected)

    def test_a_binary_linking_ffmpeg_is_refused(self):
        with self.assertRaisesRegex(package.PackageError, "wlr-video-hwdec links FFmpeg"):
            package.check_ffmpeg_linkage(self.binary("wlr-video-hwdec", ["libavcodec.so.63", "libc.so.6"]),
                                         "wlr-video-hwdec", "built binary")
        for library in ("libavcodec.so.63", "libavformat.so.63", "libavutil.so.61", "libswscale.so.9"):
            with self.subTest(library=library):
                path = self.binary("wallarium", ["libpulse.so.0", library, "libc.so.6"])
                with self.assertRaisesRegex(package.PackageError, f"wallarium links FFmpeg .*{library}"):
                    package.check_ffmpeg_linkage(path, "wallarium", "built binary")
        package.check_ffmpeg_linkage(self.binary("wallarium", ["libpulse.so.0", "libc.so.6"]),
                                     "wallarium", "built binary")

    def test_the_decode_helper_must_load_libavcodec(self):
        helper = self.binary("wlr-video-hwdec", ["libc.so.6"],
                             payload=b"\0libavcodec.so.63\0libavformat.so.63\0libavcodec.so.62\0")
        self.assertEqual(package.check_ffmpeg_linkage(helper, "wlr-video-hwdec", "built binary"), (62, 63))
        stub = self.binary("wlr-video-hwdec", ["libc.so.6"])
        with self.assertRaisesRegex(package.PackageError, "built without the VA-API shim"):
            package.check_ffmpeg_linkage(stub, "wlr-video-hwdec", "built binary")

    def test_malformed_dynamic_section_is_refused(self):
        data = bytearray(elf_with_needed(["libc.so.6"]))
        data[0x38:0x3A] = (4000).to_bytes(2, "little")  # e_phnum past the file
        path = Path(self.dir.name) / "broken"
        path.write_bytes(bytes(data))
        with self.assertRaisesRegex(package.PackageError, "program headers"):
            package.elf_dynamic(str(path), "built binary")
        (Path(self.dir.name) / "short").write_bytes(b"\x7fELF")
        with self.assertRaisesRegex(package.PackageError, "ELF header"):
            package.elf_dynamic(str(Path(self.dir.name) / "short"), "built binary")


class PackageCli(unittest.TestCase):
    def test_cli_has_no_prefix_commands(self):
        for command in ("stage", "verify", "paths", "activate", "recover", "remove", "rollback"):
            with self.subTest(command=command):
                result = subprocess.run(
                    ["/usr/bin/python3", str(TOOL), command],
                    capture_output=True, text=True, check=False)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn(f"invalid choice: {command!r}", result.stderr)


if __name__ == "__main__":
    unittest.main()
