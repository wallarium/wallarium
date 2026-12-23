"""release-archive: the downloadable Linux archive, built from fake release binaries."""

import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

TOOLS = Path(__file__).resolve().parents[1]
REPO = TOOLS.parent
sys.path.insert(0, str(TOOLS))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_release as release  # noqa: E402
from elf_fixture import elf_with_needed  # noqa: E402
from package import PackageError  # noqa: E402

BINARIES = ("wallarium", "wlr-cef-helper", "wlr-shader-worker", "wlr-script-worker", "wlr-video-hwdec",
            "wallarium-picker", "wallarium-tray")
# What release-archive reads from a checkout.
CHECKOUT_FILES = ("Cargo.toml", "dist", "crates/wlr-gui/data", "crates/wlr-web/tools/cef135/CEF-LICENSE.txt",
                  "crates/wlr-control/src/protocol/envelope.rs", "tools/package.py", "tools/package_engine.py",
                  "packaging/linux")
ENVIRON = {"SOURCE_DATE_EPOCH": "1700000000", "HOME": "/nonexistent-home"}


def fake_elf(name, machine=62, payload=b"", majors=(60, 61, 62, 63), glibc=("GLIBC_2.39", "GLIBC_ABI_DT_RELR")):
    """A 64-bit little-endian ELF executable with e_machine; only the VA-API helper loads FFmpeg."""
    if name == "wlr-video-hwdec":
        payload += b"".join(b"\0libavcodec.so.%d\0" % major for major in majors)
    return elf_with_needed(["libc.so.6"], machine, payload, {"libc.so.6": ["GCC_3.0", *glibc]})


def make_checkout(root, notices=True):
    for name in CHECKOUT_FILES:
        source, target = REPO / name, root / name
        target.parent.mkdir(parents=True, exist_ok=True)
        if source.is_dir():
            shutil.copytree(source, target)
        else:
            shutil.copy2(source, target)
    if notices:
        (root / "LICENSE").write_text("license text\n")
        (root / "THIRD-PARTY-NOTICES.md").write_text("# notices\n")
    return root


def make_target(root, machine=62, payload=b""):
    root.mkdir(parents=True)
    for name in BINARIES:
        path = root / name
        path.write_bytes(fake_elf(name, machine, payload + name.encode()))
        path.chmod(0o755)
    (root / "licenses").mkdir()
    for name in release.CRATE_LICENSES:
        (root / "licenses" / name).write_text("texts\n")
    return root


def members(archive):
    data = subprocess.run(["zstd", "-dc", str(archive)], capture_output=True, check=True).stdout
    with tarfile.open(fileobj=io.BytesIO(data)) as tar:
        return {member.name: (member, tar.extractfile(member).read() if member.isfile() else None)
                for member in tar.getmembers()}


class ReleaseArchive(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir)
        self.checkout = make_checkout(self.dir / "checkout")
        self.target = make_target(self.dir / "target")

    def build(self, out="out", **options):
        options.setdefault("checkout", str(self.checkout))
        options.setdefault("environ", ENVIRON)
        options.setdefault("strip", None)
        options.setdefault("err", io.StringIO())
        return release.build(str(self.target), str(self.dir / out), "0.0.1", **options)

    def test_archive_layout_modes_and_owner(self):
        result = self.build()
        top = "wallarium-0.0.1-x86_64-linux"
        self.assertEqual(Path(result["archive"]).name, top + ".tar.zst")
        entries = members(result["archive"])
        files = {name[len(top) + 1:] for name, (member, _) in entries.items() if member.isfile()}
        for name in BINARIES:
            self.assertIn("bin/" + name, files)
        for name in ("install.sh", "uninstall.sh", "LICENSE", "THIRD-PARTY-NOTICES.md", "README.txt",
                     "release-info.json", "share/systemd/wallarium-session.in", "share/systemd/wallarium.service",
                     "share/installer/package.py", "share/installer/package_engine.py",
                     "share/installer/leftovers.sh",
                     "share/gui/wallarium-picker.desktop", "share/gui/icons/wallarium-256.png",
                     "share/gui/plasma/metadata.json", "share/gui/plasma/main.qml",
                     "share/gui/plasma/Announce.qml", "share/gui/plasma/main.xml",
                     "share/licenses/CEF-bindings-LICENSE.txt", "share/licenses/Rust-crates.txt",
                     "share/licenses/Rust-standard-library.html", "share/xdg/wallarium.desktop",
                     "share/gnome-shell/extensions/wallarium@wallarium.github.io/metadata.json",
                     "share/gnome-shell/extensions/wallarium@wallarium.github.io/extension.js"):
            self.assertIn(name, files)
        for name, (member, _) in entries.items():
            self.assertTrue(name == top or name.startswith(top + "/"), name)
            self.assertEqual((member.uid, member.gid, member.uname, member.gname), (0, 0, "root", "root"))
            self.assertEqual(member.mtime, 1700000000)
            self.assertFalse(member.issym() or member.islnk(), name)
            executable = member.isdir() or name.endswith(("/install.sh", "/uninstall.sh")) or "/bin/" in name
            self.assertEqual(member.mode, 0o755 if executable else 0o644, name)

    def test_release_info_names_no_build_machine_path(self):
        result = self.build()
        entries = members(result["archive"])
        info_bytes = entries["wallarium-0.0.1-x86_64-linux/release-info.json"][1]
        info = json.loads(info_bytes)
        self.assertEqual(info["version"], "0.0.1")
        self.assertEqual(info["target"], "x86_64-linux")
        self.assertEqual(info["glibc"], "2.39")
        self.assertEqual(info["release"], result["release"])
        self.assertRegex(info["release"], r"^0\.0\.1-[0-9a-f]{12}$")
        self.assertIsInstance(info["control_protocol"], int)
        for name, (member, data) in entries.items():
            if data is not None and not name.split("/")[-2:-1] == ["bin"]:
                self.assertNotIn(str(self.dir).encode(), data, name)
        for name, digest in info["sha256"].items():
            data = entries["wallarium-0.0.1-x86_64-linux/" + name][1]
            self.assertEqual(hashlib.sha256(data).hexdigest(), digest, name)

    def test_two_builds_are_identical_and_the_sha256_file_matches(self):
        first = Path(self.build("one")["archive"])
        second = Path(self.build("two")["archive"])
        self.assertEqual(first.read_bytes(), second.read_bytes())
        line = Path(str(first) + ".sha256").read_text()
        self.assertEqual(line, f"{hashlib.sha256(first.read_bytes()).hexdigest()}  {first.name}\n")

    def test_refuses_a_binary_of_another_architecture(self):
        shutil.rmtree(self.target)
        self.target = make_target(self.target, machine=183)  # aarch64
        with self.assertRaisesRegex(PackageError, "not x86_64"):
            self.build()

    def test_refuses_a_binary_naming_the_build_machine(self):
        shutil.rmtree(self.target)
        self.target = make_target(self.target, payload=f"panic at {self.dir}/checkout/src/main.rs".encode())
        with self.assertRaisesRegex(PackageError, "build machine path"):
            self.build()

    def test_refuses_a_binary_that_needs_a_newer_glibc(self):
        for version in ("GLIBC_2.40", "GLIBC_2.39.1", "GLIBC_3.0", "GLIBC_PRIVATE", "GLIBC_ABI_GNU2_TLS"):
            with self.subTest(version=version):
                (self.target / "wallarium-tray").write_bytes(
                    fake_elf("wallarium-tray", glibc=("GLIBC_2.9", version)))
                with self.assertRaisesRegex(PackageError, f"wallarium-tray requires {version} of libc.so.6, "
                                            "the archive promises glibc 2.39"):
                    self.build()

    def test_refuses_a_decode_helper_without_every_promised_ffmpeg(self):
        (self.target / "wlr-video-hwdec").write_bytes(fake_elf("wlr-video-hwdec", majors=(63,)))
        with self.assertRaisesRegex(PackageError, "loads libavcodec \\(63,\\)"):
            self.build()

    def test_refuses_an_engine_that_links_ffmpeg(self):
        # Decision `video/vaapi-ffmpeg-runtime-load`: FFmpeg only in wlr-video-hwdec, at run time.
        (self.target / "wallarium").write_bytes(elf_with_needed(["libpulse.so.0", "libavcodec.so.63"]))
        with self.assertRaisesRegex(PackageError, "wallarium links FFmpeg \\(libavcodec.so.63\\)"):
            self.build()

    def test_missing_notices_need_the_explicit_flag(self):
        (self.checkout / "LICENSE").unlink()
        with self.assertRaisesRegex(PackageError, "LICENSE"):
            self.build()
        err = io.StringIO()
        result = self.build(allow_missing_notices=True, err=err)
        self.assertNotIn("LICENSE", result["files"])
        self.assertIn("LICENSE is missing", err.getvalue())


if __name__ == "__main__":
    unittest.main()
