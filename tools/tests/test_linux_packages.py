"""packaging/linux/packages/stage.sh: the system layout that the deb and the rpm take from the AUR recipe."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

TOOLS = Path(__file__).resolve().parents[1]
REPO = TOOLS.parent
sys.path.insert(0, str(TOOLS))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_aur as aur  # noqa: E402
import package_release as release  # noqa: E402
from test_package_release import BINARIES, ENVIRON, make_checkout, make_target  # noqa: E402

LIBDIR = "/usr/lib/wallarium"


class StageRelease(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir)
        checkout, target = make_checkout(self.dir / "checkout"), make_target(self.dir / "target")
        archive = release.build(str(target), str(self.dir / "out"), "0.0.1", checkout=str(checkout),
                                environ=ENVIRON, strip=None)["archive"]
        self.recipe = self.dir / "wallarium-bin"
        shutil.copytree(REPO / "packaging/aur/wallarium-bin", self.recipe)
        aur.update(archive, str(self.recipe))
        self.source = self.dir / "src"
        self.source.mkdir()
        subprocess.run(["tar", "--zstd", "-xf", archive, "-C", str(self.source)], check=True)
        self.root = self.dir / "root"

    def stage(self):
        return subprocess.run(["bash", str(REPO / "packaging/linux/packages/stage.sh"), str(self.recipe),
                               str(self.source), str(self.root), "wallarium"],
                              capture_output=True, text=True, timeout=60, check=False)

    def test_layout_paths_and_modes(self):
        done = self.stage()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual({path.name for path in (self.root / LIBDIR[1:] / "bin").iterdir()}, set(BINARIES))
        extension = self.root / "usr/share/gnome-shell/extensions/wallarium@wallarium.github.io"
        self.assertEqual({path.name for path in extension.iterdir()},
                         {path.name for path in (REPO / "dist/gnome" / extension.name).iterdir()})
        launcher = self.root / LIBDIR[1:] / "wallarium-session"
        self.assertIn(f"\nengine='{LIBDIR}/bin/wallarium'\n", launcher.read_text())
        self.assertIn(f"\nExecStart={LIBDIR}/wallarium-session serve\n",
                      (self.root / "usr/lib/systemd/user/wallarium.service").read_text())
        record = json.loads((self.root / "usr/share/wallarium/install.json").read_text())
        self.assertEqual((record["engine"], record["cef_runtime"]), (f"{LIBDIR}/bin/wallarium", f"{LIBDIR}/cef158"))
        self.assertTrue((self.root / "usr/share/licenses/wallarium/THIRD-PARTY-NOTICES.md").is_file())
        plasma = self.root / "usr/share/plasma/wallpapers/io.github.wallarium"
        data = REPO / "crates/wlr-gui/data/plasma"
        self.assertEqual({path.name for path in plasma.rglob("*") if path.is_file()},
                         {path.name for path in data.iterdir()})
        self.assertTrue((plasma / "contents/ui/main.qml").is_file())
        for path in self.root.rglob("*"):
            if path.is_symlink():
                self.assertTrue((self.root / "usr/bin" / os.readlink(path)).resolve().is_file(), path)
                continue
            executable = path.is_dir() or path.parent.name == "bin" or path == launcher
            self.assertEqual(path.stat().st_mode & 0o7777, 0o755 if executable else 0o644, path)

    def test_changed_unit_template_stops_the_build(self):
        unit = self.source / "wallarium-0.0.1-x86_64-linux/share/systemd/wallarium.service"
        unit.write_text(unit.read_text().replace("%h/.local/bin/wallarium-session serve", "%h/elsewhere serve"))
        self.assertNotEqual(self.stage().returncode, 0)

    def test_scripts_name_the_same_files_in_etc(self):
        folder = REPO / "packaging/linux/packages"
        lines = {name: re.findall(r"^files='(.*)'$", (folder / f"wallarium.{name}").read_text(), re.MULTILINE)
                 for name in ("preinst", "postinst", "postrm")}
        self.assertEqual(lines["postinst"], ["apparmor.d/wallarium xdg/autostart/wallarium.desktop"])
        self.assertEqual(lines["preinst"], lines["postinst"])
        self.assertEqual(lines["postrm"], lines["postinst"])


if __name__ == "__main__":
    unittest.main()
