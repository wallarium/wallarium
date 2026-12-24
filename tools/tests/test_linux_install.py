"""packaging/linux/install.sh and uninstall.sh on a temporary HOME with a fake systemctl.

The archive holds fake ELF binaries; nothing is started and the user's systemd is never asked:
the fake systemctl answers every call itself and logs it.
"""

import fcntl
import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import random
import re
import resource
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_release as release  # noqa: E402
from test_package_release import ENVIRON, make_checkout, make_target, BINARIES  # noqa: E402

FAKE_SYSTEMCTL = """#!/bin/sh
echo "systemctl $*" >> "$(dirname "$0")/systemctl.log"
case "$*" in
  *is-active*) [ -e "$(dirname "$0")/active" ] && exit 0; echo inactive; exit 3 ;;
esac
exit 0
"""


class StallingServer(http.server.ThreadingHTTPServer):
    """Serves `body`; each of the first `stalls` requests stops after `portion` bytes and hangs.

    Without `ranges` every answer starts from the beginning. `code` answers every request with that error."""

    def __init__(self, body, stalls, portion, ranges=True, code=None):
        super().__init__(("127.0.0.1", 0), StallingHandler)
        self.body, self.stalls, self.portion, self.ranges, self.code = body, stalls, portion, ranges, code
        self.offsets, self.closing = [], threading.Event()
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def close(self):
        self.closing.set()
        self.shutdown()
        self.server_close()


class StallingHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        server = self.server
        asked = re.fullmatch(r"bytes=(\d+)-", self.headers.get("Range", ""))
        offset = int(asked[1]) if asked else 0
        server.offsets.append(offset)
        if server.code:
            self.send_error(server.code)
            return
        if not server.ranges:
            asked, offset = None, 0
        rest = server.body[offset:]
        self.send_response(206 if asked else 200)
        if asked:
            self.send_header("Content-Range", f"bytes {offset}-{len(server.body) - 1}/{len(server.body)}")
        self.send_header("Content-Length", str(len(rest)))
        self.end_headers()
        try:
            if len(server.offsets) > server.stalls:
                self.wfile.write(rest)
                return
            self.wfile.write(rest[:server.portion])
            self.wfile.flush()
        except ConnectionError:
            return
        server.closing.wait(60)

    def log_message(self, *arguments):
        pass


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
        self.assertFalse(store.exists())
        self.assertTrue(discovery.is_symlink())

    def test_what_an_old_version_chose_has_to_be_chosen_again(self):
        """0.1.0 kept the choices in intent.json and had no settings file."""
        again = "Choose your wallpapers and settings again"
        memory = self.home / ".local/state/wallarium"
        memory.mkdir(parents=True)
        intent = memory / "intent.json"
        settings = self.home / ".config/wallarium/config.toml"
        nothing, chosen = '{"desired": {"assignments": []}}', '{"desired": {"assignments": [{"project": "/w"}]}}'
        for text, has_settings in ((nothing, False), (chosen, False), (chosen, True)):
            intent.write_text(text)
            if has_settings:
                settings.parent.mkdir(parents=True)
                settings.touch()
            done = self.install()
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            lost = text == chosen and not has_settings
            self.assertEqual(again in done.stdout, lost, done.stdout)
            self.assertEqual("Choose wallpapers in Wallarium" in done.stdout, not lost, done.stdout)
            self.assertEqual("(written when you choose something)" in done.stdout, not has_settings, done.stdout)
            self.assertEqual("(yours; installing never changes it)" in done.stdout, has_settings, done.stdout)

    def test_a_running_service_is_not_to_be_started(self):
        start = "Start the service from your graphical session"
        self.assertIn(start, self.install().stdout)
        (self.stub / "active").touch()
        done = self.install()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertNotIn(start, done.stdout)
        self.assertIn("The wallpaper service is running.", done.stdout)
        self.assertIn("at login", done.stdout)

    def test_the_settings_of_the_user_are_never_changed_and_only_a_purge_removes_them(self):
        text = b'[monitor.any]\nwallpaper = 1 # mine\r\n'
        dotfiles = self.home / "dotfiles/wallarium"
        elsewhere = self.home / "xdg"
        for kind in ("file", "read-only", "link", "folder is a link", "elsewhere"):
            with self.subTest(kind=kind):
                base = elsewhere if kind == "elsewhere" else self.home / ".config"
                environ = {"XDG_CONFIG_HOME": str(elsewhere)} if kind == "elsewhere" else {}
                folder, settings = base / "wallarium", base / "wallarium/config.toml"
                shutil.rmtree(dotfiles, ignore_errors=True)
                dotfiles.mkdir(parents=True)
                base.mkdir(exist_ok=True)
                if kind == "folder is a link":
                    folder.symlink_to(dotfiles)
                else:
                    folder.mkdir()
                if kind == "link":
                    (dotfiles / "config.toml").write_bytes(text)
                    settings.symlink_to(dotfiles / "config.toml")
                else:
                    settings.write_bytes(text)
                if kind == "read-only":
                    settings.chmod(0o400)
                before = (settings.lstat().st_ino, settings.lstat().st_mtime_ns, settings.stat().st_mode)
                for script in ("install.sh", "install.sh", "uninstall.sh"):
                    options = ("--no-cef", "--no-start", "--skip-checks") if script == "install.sh" else ()
                    done = self.run_script(script, *options, **environ)
                    self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
                    self.assertIn(str(settings), done.stdout)
                    self.assertEqual(settings.read_bytes(), text)
                    self.assertEqual((settings.lstat().st_ino, settings.lstat().st_mtime_ns, settings.stat().st_mode),
                                     before)
                purged = self.run_script("uninstall.sh", "--purge", **environ)
                self.assertEqual(purged.returncode, 0, purged.stdout + purged.stderr)
                self.assertFalse(os.path.lexists(folder))
                if "link" in kind:
                    self.assertEqual((dotfiles / "config.toml").read_bytes(), text, "the target is the user's")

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
        build = (repo / "packaging/linux/packages/build.sh").read_text()
        self.assertEqual(set(re.findall(r"wallarium-cef(\d+)", build)), {version.split(".")[0]})

    def test_the_window_names_no_version_of_the_browser_runtime(self):
        """The option of the installation command brings the right one."""
        for path in ("crates/wlr-gui/ui/errors.slint", "crates/wlr-gui/translations/ru/LC_MESSAGES/wlr-gui.po"):
            text = (TOOLS.parent / path).read_text()
            self.assertNotRegex(text, r"wallarium-cef\d", path)
            self.assertIn("Run the installation command from github.com/wallarium/wallarium again with the option "
                          "--web.", text, path)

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

    def path_without(self, *missing):
        """A PATH with the stubs and every program of the system but the `missing` ones."""
        tools = self.dir / "-".join(("without", *missing))
        if not tools.exists():
            tools.mkdir()
            for path in Path("/usr/bin").iterdir():
                if path.name not in missing:
                    (tools / path.name).symlink_to(path)
        return f"{self.stub}:{tools}"

    def installer_from(self, server, name, size):
        """An unpacked archive whose install.sh takes its CEF archive from `server`."""
        archive = self.home / "archive"
        shutil.copytree(self.archive, archive)
        script = archive / "install.sh"
        text = script.read_text()
        for key, value in (("CEF_URL", f"http://127.0.0.1:{server.server_port}/cef"), ("CEF_DIST", name),
                           ("CEF_SHA256", hashlib.sha256(server.body).hexdigest()), ("CEF_SIZE", size),
                           ("DOWNLOAD_STALL", 1), ("DOWNLOAD_ATTEMPTS", 3), ("DOWNLOAD_LIMIT", 6)):
            text, count = re.subn(rf"^{key}=.*$", f"{key}={value}", text, flags=re.M)
            self.assertEqual(count, 1, key)
        script.write_text(text)
        # The fake libraries are not ELF files.
        (self.stub / "strip").write_text("#!/bin/sh\n")
        (self.stub / "strip").chmod(0o755)
        return archive

    def fake_cef(self, name):
        packed = io.BytesIO()
        noise = random.Random(1).randbytes(100_000)
        with tarfile.open(fileobj=packed, mode="w:bz2") as tar:
            for path in ("Release/libcef.so", "Release/libvk_swiftshader.so", "Release/v8_context_snapshot.bin",
                         "Release/vk_swiftshader_icd.json", "Resources/icudtl.dat", "Resources/resources.pak",
                         "Resources/chrome_100_percent.pak", "Resources/chrome_200_percent.pak",
                         "Resources/locales/en-US.pak", "LICENSE.txt", "CREDITS.html"):
                data = noise if path == "Release/libcef.so" else path.encode()
                entry = tarfile.TarInfo(f"{name}/{path}")
                entry.size = len(data)
                tar.addfile(entry, io.BytesIO(data))
        return packed.getvalue()

    def downloads(self, *, continuing=False):
        """Every download tool of this machine, each with a home of its own; `continuing`: not wget2,
        which starts every attempt from the beginning."""
        for tool in ("curl", "wget"):
            if shutil.which(tool, path="/usr/bin"):
                version = subprocess.run([tool, "--version"], capture_output=True, text=True, check=True).stdout
                if continuing and "Wget2" in version:
                    continue
                self.setUp()
                yield tool

    def download_with(self, tool, *, stalls=0, portion=0, size=None, largest_file=None, **behaviour):
        """Runs install.sh with only `tool` to download; returns it and the offsets it asked for."""
        name = "cef_fake"
        server = StallingServer(self.fake_cef(name), stalls, portion, **behaviour)
        self.addCleanup(server.close)
        archive = self.installer_from(server, name, size or len(server.body))
        other = {"curl": "wget", "wget": "curl"}[tool]
        env = {"HOME": str(self.home), "PATH": self.path_without(other), "XDG_RUNTIME_DIR": str(self.runtime)}
        limit = None
        if largest_file:
            def limit():
                resource.setrlimit(resource.RLIMIT_FSIZE, (largest_file, largest_file))
        # Python ignores SIGXFSZ; kept so, a write above the limit fails like one on a full disk.
        done = subprocess.run(["/bin/sh", str(archive / "install.sh"), "--no-start", "--skip-checks", "--systemctl",
                               str(self.systemctl)], env=env, capture_output=True, text=True, timeout=120, check=False,
                              preexec_fn=limit, restore_signals=False)
        return done, server.offsets

    def assert_downloaded(self, done):
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("SHA-256 verified", done.stdout)
        self.assertTrue((self.home / ".local/share/wallarium/runtime/cef158-158.0.7/libcef.so").is_file())

    def assert_not_downloaded(self, done, *reasons):
        self.assertNotEqual(done.returncode, 0)
        _, found, failure = done.stderr.rpartition("install.sh: CEF download failed: ")
        self.assertTrue(found, done.stdout + done.stderr)
        for reason in reasons:
            self.assertIn(reason, failure)
        self.assertFalse((self.home / ".local/opt").exists())
        self.assertEqual(list((self.home / ".local/share/wallarium").glob(".install.*")), [])

    def test_a_stalled_download_continues_where_it_stopped(self):
        for tool in self.downloads(continuing=True):
            # Four stalls with three attempts allowed: any growth is progress.
            done, offsets = self.download_with(tool, stalls=4, portion=100)
            self.assert_downloaded(done)
            self.assertEqual(offsets, [0, 100, 200, 300, 400])

    def test_a_download_without_data_ends_with_what_to_do(self):
        for tool in self.downloads():
            done, offsets = self.download_with(tool, stalls=99)
            self.assert_not_downloaded(done, "stopped at 0 MB after 3 attempts", "--cef-archive FILE", "--no-cef")
            self.assertEqual(offsets, [0, 0, 0])

    def test_a_download_that_creeps_ends_too(self):
        for tool in self.downloads(continuing=True):
            done, offsets = self.download_with(tool, stalls=99, portion=10)
            self.assert_not_downloaded(done, "after 6 attempts")
            self.assertEqual(offsets, [0, 10, 20, 30, 40, 50])

    def test_a_server_that_cannot_continue_a_file(self):
        for tool in self.downloads():
            done, _ = self.download_with(tool, stalls=1, portion=50_000, ranges=False)
            self.assert_downloaded(done)
        for tool in self.downloads():
            # Every answer stops at the same place: the second and later ones are no progress.
            done, offsets = self.download_with(tool, stalls=99, portion=50_000, ranges=False)
            self.assert_not_downloaded(done, "Check the network")
            self.assertLessEqual(len(offsets), 6)

    def test_a_refused_download_stops_at_once(self):
        for tool in self.downloads():
            done, offsets = self.download_with(tool, code=404)
            self.assert_not_downloaded(done, {"curl": "HTTP 404", "wget": "the server refused the file"}[tool])
            self.assertEqual(len(offsets), 1)

    def test_a_full_disk_stops_the_download_at_once(self):
        for tool in self.downloads():
            done, offsets = self.download_with(tool, largest_file=65536)
            # wget2 may end without an error.
            self.assert_not_downloaded(done, "MB free on this disk")
            self.assertEqual(len(offsets), 1)

    def test_another_file_in_place_of_the_archive_is_refused_with_its_size(self):
        for tool in self.downloads():
            done, offsets = self.download_with(tool, size=500_000)
            self.assert_not_downloaded(done, "ended with", "of 500000 bytes", "--cef-archive FILE")
            self.assertEqual(len(offsets), 1)

    def test_a_download_above_the_size_of_the_file_stops(self):
        for tool in self.downloads():
            done, offsets = self.download_with(tool, stalls=99, portion=50_000, size=40_000)
            self.assert_not_downloaded(done, "more than the 40000 bytes")
            self.assertEqual(len(offsets), 1)

    def test_strip_is_required_only_with_web_wallpapers(self):
        # The engine refuses a libcef.so with its symbols, so an installation without strip has no Web wallpapers.
        path = self.path_without("strip")
        archive = self.dir / "no-cef.tar.bz2"
        archive.write_bytes(b"not cef")
        for options, required in ((["--cef-archive", str(archive)], True), (["--no-cef"], False)):
            with self.subTest(options=options):
                done = self.run_script("install.sh", "--no-start", *options, PATH=path)
                self.assertEqual("package binutils" in done.stderr, required, done.stderr)

    def test_the_gnome_extension_is_installed_updated_and_removed(self):
        extension = self.home / ".local/share/gnome-shell/extensions/wallarium@wallarium.github.io"
        # Where GNOME Shell is not on the PATH the extension is still there, for a GNOME that comes later.
        done = self.run_script("install.sh", "--no-cef", "--no-start", "--skip-checks",
                               PATH=self.path_without("gnome-shell"))
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertNotIn("gnome-extensions enable", done.stdout)
        shutil.rmtree(extension)
        (self.stub / "gnome-shell").write_text("#!/bin/sh\nexit 1\n")
        (self.stub / "gnome-shell").chmod(0o755)
        done = self.install()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(json.loads((extension / "metadata.json").read_text())["uuid"], extension.name)
        self.assertIn("log out and in", done.stdout)
        # In the summary at the end, not among the notes of a step.
        summary = done.stdout.split(" installed:\n")[1]
        self.assertIn("  log out and in", summary)
        self.assertIn(f"  gnome-extensions enable {extension.name}\n", summary)
        self.assertNotRegex(done.stdout, "note: .*gnome-extensions")
        # Unchanged files need no new login.
        self.assertNotIn("log out and in", self.install().stdout)
        # The archive's uninstall.sh takes the whole directory, also what gui-uninstall leaves to the user.
        (extension / "extension.js").write_text("// mine\n")
        (extension / "notes.txt").touch()
        done = self.run_script("uninstall.sh")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        named = re.findall(r"^removing (.*) too: ", done.stdout, re.MULTILINE)
        self.assertEqual(set(named), {str(extension / "extension.js"), str(extension / "notes.txt")})
        self.assertNotIn("left in place", done.stdout)
        # Without the launcher it is not known which release the files are from, nor which of them were changed.
        self.assertEqual(self.install().returncode, 0)
        (self.home / ".local/bin/wallarium-session").unlink()
        done = self.run_script("uninstall.sh")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertNotIn("changed or added", done.stdout)
        self.assertIn(f"removed {extension}\n", done.stdout)
        # Nothing is left, not even an empty folder.
        self.assertFalse((self.home / ".local/share").exists() and list((self.home / ".local/share").iterdir()))

    def test_uninstall_takes_a_link_and_not_its_target(self):
        extension = self.home / ".local/share/gnome-shell/extensions/wallarium@wallarium.github.io"
        self.assertEqual(self.install().returncode, 0)
        checkout = self.home / "checkout"
        shutil.move(extension, checkout)
        extension.symlink_to(checkout)
        self.assertEqual(self.run_script("uninstall.sh").returncode, 0)
        self.assertFalse(extension.is_symlink())
        self.assertEqual(len(list(checkout.iterdir())), 4)

    def test_folders_that_the_user_keeps_elsewhere_stay_links(self):
        folders = (".local/bin", ".local/share", ".config/systemd/user")
        for name in folders:
            (self.home / "dotfiles" / name).mkdir(parents=True)
            (self.home / name).parent.mkdir(parents=True, exist_ok=True)
            (self.home / name).symlink_to(self.home / "dotfiles" / name)
        for name in ("install.sh", "uninstall.sh"):
            done = self.install() if name == "install.sh" else self.run_script(name)
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            self.assertEqual([folder for folder in folders if not (self.home / folder).is_symlink()], [])
            files = [path for path in (self.home / "dotfiles").rglob("*") if not path.is_dir()]
            self.assertEqual(bool(files), name == "install.sh", files)

    def test_scripts_change_nothing_while_another_installation_runs(self):
        self.assertEqual(self.install().returncode, 0)
        lock = self.home / ".local/share/wallarium/.install-lock"
        with lock.open("a") as other:
            fcntl.flock(other, fcntl.LOCK_EX)
            before = {path: path.lstat().st_mtime_ns for path in self.home.rglob("*") if path != lock}
            for run in (self.install, lambda: self.run_script("uninstall.sh")):
                done = run()
                self.assertNotEqual(done.returncode, 0)
                self.assertIn("another installation or removal of Wallarium is running", done.stderr)
                self.assertEqual({path: path.lstat().st_mtime_ns for path in self.home.rglob("*") if path != lock},
                                 before)
        self.assertEqual(self.run_script("uninstall.sh").returncode, 0)
        self.assertFalse(lock.exists())

    def test_the_lock_covers_every_step_of_the_script(self):
        # The fake systemctl is asked by engine-install, and by uninstall.sh first of all.
        lock = self.home / ".local/share/wallarium/.install-lock"
        self.systemctl.write_text(FAKE_SYSTEMCTL.replace("case", f"flock -n '{lock}' true && echo FREE "
                                                         '>> "$(dirname "$0")/systemctl.log"\ncase', 1))
        python = self.stub / "python3"
        python.write_text(f"""#!/bin/sh
case "$*" in *gui-install*|*gui-uninstall*) flock -n '{lock}' true && echo FREE >> "{self.stub}/systemctl.log" ;; esac
exec {sys.executable} "$@"
""")
        python.chmod(0o755)
        for done in (self.install(), self.run_script("uninstall.sh")):
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        log = (self.stub / "systemctl.log").read_text()
        self.assertIn("daemon-reload", log)
        self.assertNotIn("FREE", log)

    def test_what_gui_install_refuses_is_refused_before_the_engine_is_switched(self):
        extension = self.home / ".local/share/gnome-shell/extensions/wallarium@wallarium.github.io"
        extension.parent.mkdir(parents=True)
        extension.write_text("a file")
        done = self.install()
        self.assertNotEqual(done.returncode, 0)
        self.assertIn(f"not a directory: {extension}", done.stderr)
        self.assertFalse((self.home / ".local/bin/wallarium-session").exists())
        self.assertFalse((self.stub / "systemctl.log").exists())
        # A link in the same place is no reason to refuse.
        extension.unlink()
        checkout = self.home / "checkout"
        checkout.mkdir()
        extension.symlink_to(checkout)
        done = self.install()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertTrue((extension / "extension.js").is_file() and not extension.is_symlink())
        self.assertEqual(list(checkout.iterdir()), [])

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
