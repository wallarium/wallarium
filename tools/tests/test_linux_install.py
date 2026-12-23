"""packaging/linux/install.sh and uninstall.sh on a temporary HOME with a fake systemctl.

The archive holds fake ELF binaries; nothing is started and the user's systemd is never asked:
the fake systemctl answers every call itself and logs it.
"""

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
sys.path.insert(0, str(TOOLS))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_release as release  # noqa: E402
from test_package_release import ENVIRON, make_checkout, make_target, BINARIES  # noqa: E402

FAKE_SYSTEMCTL = """#!/bin/sh
echo "systemctl $*" >> "$(dirname "$0")/systemctl.log"
case "$*" in
  *is-active*) echo inactive; exit 3 ;;
esac
exit 0
"""


class LinuxInstall(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.dir = Path(tempfile.mkdtemp())
        checkout = make_checkout(cls.dir / "checkout")
        target = make_target(cls.dir / "target")
        result = release.build(str(target), str(cls.dir / "out"), "0.0.1", checkout=str(checkout),
                               environ=ENVIRON, strip=None)
        cls.release_id = result["release"]
        unpack = cls.dir / "unpack"
        unpack.mkdir()
        subprocess.run(["tar", "--zstd", "-xf", result["archive"], "-C", str(unpack)], check=True)
        cls.archive = unpack / "wallarium-0.0.1-x86_64-linux"

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.dir)

    def setUp(self):
        self.home = Path(tempfile.mkdtemp(dir=self.dir))
        self.runtime = Path(tempfile.mkdtemp(dir=self.dir))
        self.stub = Path(tempfile.mkdtemp(dir=self.dir))
        self.systemctl = self.stub / "systemctl"
        self.systemctl.write_text(FAKE_SYSTEMCTL)
        self.systemctl.chmod(0o755)

    def run_script(self, name, *arguments, **environ):
        env = {"HOME": str(self.home), "PATH": f"{self.stub}:/usr/bin:/bin",
               "XDG_RUNTIME_DIR": str(self.runtime), **environ}
        return subprocess.run(["/bin/sh", str(self.archive / name), *arguments, "--systemctl", str(self.systemctl)],
                              env=env, capture_output=True, text=True, timeout=120, check=False)

    def install(self, *arguments):
        return self.run_script("install.sh", "--no-cef", "--no-start", "--skip-checks", *arguments)

    def test_leftovers_of_a_killed_installer_are_removed(self):
        data = self.home / ".local/share/wallarium"
        ended = subprocess.Popen(["/bin/true"])
        ended.wait()
        for run in (self.install, lambda: self.run_script("uninstall.sh")):
            data.mkdir(parents=True, exist_ok=True)
            killed = data / f".install.{ended.pid}.AbC123"
            (killed / "cef").mkdir(parents=True)
            living = data / f".install.{os.getpid()}.AbC123"
            other = [data / ".install.notes.AbC123", data / f".install.{ended.pid}", living]
            for path in other:
                path.mkdir(exist_ok=True)
            link = data / f".install.{ended.pid}.Link00"
            target = self.home / "kept"
            target.mkdir(exist_ok=True)
            if not link.is_symlink():
                link.symlink_to(target)
            done = run()
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            self.assertFalse(killed.exists())
            for path in (*other, link, target):
                self.assertTrue(path.exists(), path)

    def test_uninstall_removes_a_half_copied_browser_runtime(self):
        self.assertEqual(self.install().returncode, 0)
        runtime = self.home / ".local/share/wallarium/runtime"
        (runtime / "cef158-158.0.7.partial/locales").mkdir(parents=True)
        gone = self.run_script("uninstall.sh")
        self.assertEqual(gone.returncode, 0, gone.stdout + gone.stderr)
        self.assertFalse(runtime.exists())

    def test_install_reinstall_and_uninstall(self):
        done = self.install()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        release_dir = self.home / ".local/opt/wallarium/releases" / self.release_id
        self.assertTrue((release_dir / "release-info.json").is_file())
        launcher = (self.home / ".local/bin/wallarium-session").read_text()
        self.assertIn(f"\nengine='{release_dir}/bin/wallarium'\n", launcher)
        self.assertTrue((self.home / ".config/systemd/user/wallarium.service").is_file())
        record = json.loads((self.home / ".local/share/wallarium/install.json").read_text())
        self.assertEqual(record["engine"], f"{release_dir}/bin/wallarium")
        # The work directory was in the data directory, never in a small /tmp, and is gone.
        self.assertEqual(list((self.home / ".local/share/wallarium").glob(".install.*")), [])
        self.assertEqual(set(record["workers"]), {"shader", "script", "cef_helper", "video_hwdec"})
        self.assertTrue(all(path.startswith(str(release_dir) + "/") for path in record["workers"].values()))
        self.assertNotIn("cef_runtime", record)
        picker = (self.home / ".local/share/applications/wallarium-picker.desktop").read_text()
        self.assertIn(f"Exec={release_dir}/bin/wallarium-picker", picker)
        for name in ("wallarium", "wallarium-picker", "wallarium-tray"):
            self.assertEqual(os.readlink(self.home / ".local/bin" / name), f"{release_dir}/bin/{name}")
        log = (self.stub / "systemctl.log").read_text()
        self.assertNotIn(" start ", log)
        self.assertNotIn("import-environment", log)

        again = self.install()
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertIn("already", again.stdout)

        (self.home / ".config/wallarium").mkdir(parents=True)
        (self.home / ".config/wallarium/desired.json").write_text("{}")
        store = self.runtime / "wallarium/store"
        store.mkdir(parents=True)
        (store / "manager.json").touch()
        discovery = store.parent / "manager.sock"
        discovery.symlink_to(store / "manager.sock")
        gone = self.run_script("uninstall.sh")
        self.assertEqual(gone.returncode, 0, gone.stdout + gone.stderr)
        self.assertFalse((self.home / ".local/opt/wallarium").exists())
        self.assertFalse((self.home / ".local/bin/wallarium-session").exists())
        self.assertFalse((self.home / ".config/systemd/user/wallarium.service").exists())
        self.assertFalse((self.home / ".local/share/wallarium/install.json").exists())
        self.assertFalse((self.home / ".local/share/applications/wallarium-picker.desktop").exists())
        for name in ("wallarium", "wallarium-picker", "wallarium-tray"):
            self.assertFalse(os.path.lexists(self.home / ".local/bin" / name), name)
        self.assertTrue((self.home / ".config/wallarium/desired.json").exists())
        self.assertFalse(store.exists())
        self.assertTrue(discovery.is_symlink())

        purged = self.run_script("uninstall.sh", "--purge")
        self.assertEqual(purged.returncode, 0, purged.stdout + purged.stderr)
        self.assertFalse((self.home / ".config/wallarium").exists())

    def release_copies(self, *names):
        """Unpack this release under other names; the release directory."""
        releases = self.home / ".local/opt/wallarium/releases"
        for name in names:
            shutil.copytree(releases / self.release_id, releases / name)
        return releases

    def completed(self, name):
        """Record `name` as the last completely installed release."""
        record = self.home / ".local/share/wallarium/gui-install.json"
        value = json.loads(record.read_text())
        value["release"] = str(self.home / ".local/opt/wallarium/releases" / name)
        record.write_text(json.dumps(value))

    def launch(self, name):
        launcher = self.home / ".local/bin/wallarium-session"
        launcher.write_text(launcher.read_text().replace(self.release_id, name))

    def test_the_last_completely_installed_release_is_kept_over_later_broken_ones(self):
        self.assertEqual(self.install().returncode, 0)
        releases = self.release_copies("0.0.0-works", "0.0.0-broken", "0.0.0-broken-too")
        # Both broken releases switched the launcher, but their installation did not reach its end.
        self.completed("0.0.0-works")
        self.launch("0.0.0-broken-too")
        for _ in range(2):  # Installing again removes nothing more.
            done = self.install()
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            self.assertEqual({path.name for path in releases.iterdir()}, {self.release_id, "0.0.0-works"})

    def test_without_a_record_of_a_complete_installation_no_release_is_removed(self):
        self.assertEqual(self.install().returncode, 0)
        record = self.home / ".local/share/wallarium/gui-install.json"
        releases = self.release_copies("0.0.0-a", "0.0.0-b")
        for lost in ("record", "release"):
            with self.subTest(lost=lost):
                self.completed("0.0.0-gone")
                self.launch("0.0.0-b")
                if lost == "record":
                    record.unlink()
                self.assertEqual(self.install().returncode, 0)
                self.assertEqual({path.name for path in releases.iterdir()}, {self.release_id, "0.0.0-a", "0.0.0-b"})

    def browser_runtime(self, name, marker="another archive"):
        """An installed browser runtime, as install.sh leaves it."""
        path = self.home / ".local/share/wallarium/runtime" / name
        path.mkdir(parents=True, mode=0o700)
        (path / "libcef.so").write_text(name)
        (path / ".wallarium-cef-sha256").write_text(marker + "\n")
        return path

    def script_value(self, name):
        script = (self.archive / "install.sh").read_text()
        return re.search(rf"^{name}=(\S+)$", script, re.M).group(1)

    def installed_before_0_1_0(self):
        """A complete installation of a release that does not name its runtime; its runtime directory."""
        self.assertEqual(self.install().returncode, 0)
        releases = self.release_copies("0.0.4-old")
        info = releases / "0.0.4-old/release-info.json"
        value = json.loads(info.read_text())
        del value["cef"]
        info.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
        shutil.rmtree(releases / self.release_id)
        self.completed("0.0.4-old")
        self.launch("0.0.4-old")
        old = self.browser_runtime("cef135-135.0.17")
        self.record_runtime(old)
        return old

    def record_runtime(self, path):
        record = self.home / ".local/share/wallarium/install.json"
        record.write_text(json.dumps({**json.loads(record.read_text()), "cef_runtime": str(path)}))

    def recorded_runtime(self):
        return json.loads((self.home / ".local/share/wallarium/install.json").read_text()).get("cef_runtime")

    def test_an_update_keeps_the_browser_runtime_of_the_previous_release_only(self):
        old = self.installed_before_0_1_0()
        version = self.script_value("CEF_VERSION")
        new = self.browser_runtime(f"cef158-{version}", self.script_value("CEF_SHA256"))
        foreign = self.home / ".local/share/wallarium/runtime/cef-mine-1.0"
        foreign.mkdir()
        with_cef = ("install.sh", "--no-start", "--skip-checks")
        done = self.run_script(*with_cef)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(self.recorded_runtime(), str(new))
        self.assertTrue(old.is_dir(), "the previous release needs it")
        # The next update replaces a release that works with the new runtime.
        self.release_copies("0.1.0-previous")
        self.completed("0.1.0-previous")
        done = self.run_script(*with_cef)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertFalse(old.exists())
        self.assertIn(f"removed {old}\n", done.stdout)
        self.assertTrue(new.is_dir() and foreign.is_dir())
        gone = self.run_script("uninstall.sh")
        self.assertEqual(gone.returncode, 0, gone.stdout + gone.stderr)
        self.assertFalse(new.exists())
        self.assertTrue(foreign.is_dir())

    def test_an_interrupted_removal_does_not_leave_a_runtime_that_looks_installed(self):
        """rm is killed after its first file, as by a power cut; the marker may be what is left."""
        old = self.installed_before_0_1_0()
        version = self.script_value("CEF_VERSION")
        new = self.browser_runtime(f"cef158-{version}", self.script_value("CEF_SHA256"))
        rm = self.stub / "rm"
        for script, runtime in (("install.sh", old), ("uninstall.sh", new)):
            with self.subTest(script=script):
                if script == "install.sh":  # no remaining release needs the old runtime
                    info = self.home / ".local/opt/wallarium/releases/0.0.4-old/release-info.json"
                    value = {**json.loads(info.read_text()), "cef": version}
                    info.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
                rm.write_text(f"""#!/bin/sh
for path; do case $path in *runtime/{runtime.name}*)
  if [ -d "$path" ]; then /bin/rm -f "$path/libcef.so"; kill -9 $PPID; exit 1; fi ;;
esac; done
exec /bin/rm "$@"
""")
                rm.chmod(0o755)
                options = ("--no-start", "--skip-checks") if script == "install.sh" else ()
                self.assertEqual(self.run_script(script, *options).returncode, -9)
                rm.unlink()
                self.assertFalse(runtime.exists())
                left = runtime.with_name(runtime.name + ".partial")
                self.assertTrue((left / ".wallarium-cef-sha256").is_file())
                (left / ".wallarium-cef-sha256").unlink()  # nor does the clean-up need the marker
                done = self.install() if script == "install.sh" else self.run_script("uninstall.sh")
                self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
                self.assertFalse(left.exists())

    def test_the_runtime_of_a_release_is_read_whatever_the_layout_of_its_record(self):
        old = self.installed_before_0_1_0()
        info = self.home / ".local/opt/wallarium/releases/0.0.4-old/release-info.json"
        value = {**json.loads(info.read_text()), "cef": "135.0.17"}
        for text in (json.dumps(value), json.dumps(value, indent=8), "not json"):
            with self.subTest(text=text[:20]):
                info.write_text(text)
                self.completed("0.0.4-old")
                done = self.install()
                self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
                self.assertTrue(old.is_dir())
        self.assertIn("no browser runtime was removed", done.stderr)

    def test_an_update_without_the_browser_does_not_claim_a_runtime(self):
        old = self.installed_before_0_1_0()
        done = self.install()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        # The manager refuses the recorded runtime of another build (manager_cef_runtime.rs).
        self.assertEqual(self.recorded_runtime(), str(old))
        self.assertIn(f"not changed (--no-cef): Web wallpapers work only with CEF {self.script_value('CEF_VERSION')}",
                      done.stdout)
        self.assertTrue(old.is_dir())
        gone = self.run_script("uninstall.sh")
        self.assertEqual(gone.returncode, 0, gone.stdout + gone.stderr)
        self.assertFalse(old.exists())

    def test_every_place_names_the_same_browser_runtime(self):
        repo = TOOLS.parent
        version = self.script_value("CEF_VERSION")
        for path, pattern in (
                ("packaging/linux/uninstall.sh", r"^CEF_VERSION=(\S+)$"),
                ("packaging/aur/wallarium-cef158-bin/PKGBUILD", r"^pkgver=(\S+)$"),
                ("crates/wlr-app/src/manager_cef_runtime.rs", r'^pub\(crate\) const VERSION: &str = "(\S+)";$')):
            with self.subTest(path=path):
                self.assertEqual(re.findall(pattern, (repo / path).read_text(), re.M), [version])
        helper = (repo / "crates/wlr-web/src/cef/helper.rs").read_text()
        numbers = re.search(r"^const VERSION: \[i32; 8\] = \[(\d+), (\d+), (\d+),", helper, re.M).groups()
        self.assertEqual(".".join(numbers), version)
        info = json.loads((self.archive / "release-info.json").read_text())
        self.assertEqual(info["cef"], version)

    def test_the_installation_is_writable_only_by_its_owner_under_umask_002(self):
        def writable():
            top = self.home / ".local"
            return [str(path) for path in (self.home, top, top / "bin", *top.joinpath("opt").rglob("*"), top / "opt")
                    if not path.is_symlink() and path.stat().st_mode & 0o022]

        self.addCleanup(os.umask, os.umask(0o002))
        for path in (".local", ".local/opt", ".local/bin"):  # as another program leaves them
            (self.home / path).mkdir()
        self.assertTrue(writable())
        done = self.install()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(writable(), [])
        self.assertIn(f"write access from {self.home}/.local/opt:", done.stdout)
        # An installation left group-writable by an older installer is repaired by installing again.
        (self.home / ".local/opt/wallarium/releases").chmod(0o775)
        again = self.install()
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertEqual(writable(), [])

    def test_an_older_glibc_is_refused_before_anything_is_installed(self):
        getconf = self.stub / "getconf"
        for answer, refused in (("glibc 2.36", True), ("", True), ("glibc 2.39", False), ("glibc 2.100", False)):
            with self.subTest(answer=answer):
                getconf.write_text(f"#!/bin/sh\necho '{answer}'\n")
                getconf.chmod(0o755)
                done = self.run_script("install.sh", "--no-cef", "--no-start")
                self.assertEqual("glibc 2.39 or newer" in done.stderr, refused, done.stderr)
                if refused:
                    self.assertNotEqual(done.returncode, 0)
                    self.assertFalse((self.home / ".local").exists())

    def test_a_refused_web_sandbox_is_a_warning_with_its_reason(self):
        bwrap = self.stub / "bwrap"
        archive = self.dir / "no-cef.tar.bz2"
        archive.write_bytes(b"not cef")
        reason = "bwrap: setting up uid map: Permission denied"
        warning = f"bubblewrap cannot create a sandbox ({reason}): Web wallpapers will not start"
        for refuses, options, warned in ((True, ["--cef-archive", str(archive)], True),
                                         (False, ["--cef-archive", str(archive)], False),
                                         (True, ["--no-cef"], False)):
            with self.subTest(refuses=refuses, options=options):
                bwrap.write_text(f"#!/bin/sh\necho '{reason}' >&2\nexit 1\n" if refuses else "#!/bin/sh\n")
                bwrap.chmod(0o755)
                done = self.run_script("install.sh", "--no-start", *options, WLR_TOOL_BWRAP=str(bwrap))
                warnings, _, missing = done.stderr.partition("missing dependencies")
                self.assertEqual(warning in warnings, warned, done.stderr)
                self.assertNotIn("bubblewrap", missing)

    def test_bubblewrap_is_required_only_with_web_wallpapers(self):
        archive = self.dir / "no-cef.tar.bz2"
        archive.write_bytes(b"not cef")
        for options, required in ((["--cef-archive", str(archive)], True), (["--no-cef"], False)):
            with self.subTest(options=options):
                done = self.run_script("install.sh", "--no-start", *options, WLR_TOOL_BWRAP=str(self.stub / "absent"))
                self.assertEqual("package bubblewrap" in done.stderr, required, done.stderr)

    def test_strip_is_required_only_with_web_wallpapers(self):
        # The engine refuses a libcef.so with its symbols, so an installation without strip has no Web wallpapers.
        tools = self.stub / "tools"
        tools.mkdir()
        for path in Path("/usr/bin").iterdir():
            if path.name != "strip":
                (tools / path.name).symlink_to(path)
        archive = self.dir / "no-cef.tar.bz2"
        archive.write_bytes(b"not cef")
        for options, required in ((["--cef-archive", str(archive)], True), (["--no-cef"], False)):
            with self.subTest(options=options):
                done = self.run_script("install.sh", "--no-start", *options, PATH=f"{self.stub}:{tools}")
                self.assertEqual("package binutils" in done.stderr, required, done.stderr)

    def test_the_gnome_extension_goes_only_where_gnome_shell_is(self):
        extension = self.home / ".local/share/gnome-shell/extensions/wallarium@wallarium.github.io"
        (self.stub / "gnome-shell").write_text("#!/bin/sh\nexit 1\n")
        (self.stub / "gnome-shell").chmod(0o755)
        done = self.install()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(json.loads((extension / "metadata.json").read_text())["uuid"], extension.name)
        self.assertIn("log out and in", done.stdout)
        self.assertIn(f"gnome-extensions enable {extension.name}", done.stdout)
        # Unchanged files need no new login; a stale file does not survive.
        self.assertNotIn("log out and in", self.install().stdout)
        (extension / "old.js").touch()
        self.assertIn("log out and in", self.install().stdout)
        self.assertFalse((extension / "old.js").exists())
        self.assertEqual(self.run_script("uninstall.sh").returncode, 0)
        self.assertFalse(extension.exists())

    def test_a_cef_archive_with_a_wrong_sha256_installs_nothing(self):
        fake = self.dir / "fake-cef.tar.bz2"
        fake.write_bytes(b"not cef")
        done = self.run_script("install.sh", "--no-start", "--skip-checks", "--cef-archive", str(fake))
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("SHA-256", done.stderr)
        self.assertFalse((self.home / ".local/opt").exists())
        self.assertFalse((self.home / ".local/bin/wallarium-session").exists())

    def test_a_damaged_unpacked_archive_is_refused(self):
        copy = self.dir / "damaged"
        shutil.copytree(self.archive, copy)
        self.addCleanup(shutil.rmtree, copy)
        (copy / "bin/wallarium-tray").write_bytes(b"\x7fELF changed")
        env = {"HOME": str(self.home), "PATH": "/usr/bin:/bin", "TMPDIR": str(self.dir)}
        done = subprocess.run(["/bin/sh", str(copy / "install.sh"), "--no-cef", "--no-start", "--skip-checks",
                               "--systemctl", str(self.systemctl)], env=env, capture_output=True, text=True,
                              timeout=120, check=False)
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("damaged", done.stderr)
        self.assertFalse((self.home / ".local/opt/wallarium/releases" / self.release_id).exists())

    def test_contradicting_flags_are_refused(self):
        done = self.run_script("install.sh", "--no-start", "--niri-autostart")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("contradict", done.stderr)


if __name__ == "__main__":
    unittest.main()
