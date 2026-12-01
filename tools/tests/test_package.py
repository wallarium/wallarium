"""CLI and OS packaging checks for the installers."""

import json
from pathlib import Path
import re
import subprocess
import unittest

TOOL = Path(__file__).resolve().parents[1] / "package.py"
REPO = TOOL.parents[1]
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
        self.assertEqual(record["version"], 1)
        self.assertEqual(record["service_unit"], "wallarium.service")
        self.assertEqual(record["workers"], {
            "shader": f"{PACKAGE_LIBDIR}/bin/wlr-shader-worker",
            "script": f"{PACKAGE_LIBDIR}/bin/wlr-script-worker",
            "cef_helper": f"{PACKAGE_LIBDIR}/bin/wlr-cef-helper"})
        self.assertEqual(record["cef_runtime"], f"{PACKAGE_LIBDIR}/cef135")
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
                        advice.index("systemctl --user start wallarium.service"))
        self.assertNotIn("restart", advice.lower())
        self.assertIn("<name>.old-v<N>", advice)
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
