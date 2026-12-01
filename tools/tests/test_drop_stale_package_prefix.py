"""tools/drop-stale-package-prefix.sh on a temporary HOME (decision
`packaging/no-prefix-model`).

User paths and process entries are fixtures in a temporary directory. `systemctl` is a stub.
The script reads the real mount information and scans `/etc/systemd/user` for the fixture path.
"""

import fcntl
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools" / "drop-stale-package-prefix.sh"
KIND = "wallarium-user-prefix"

STUB_SYSTEMCTL = """#!/bin/sh
# Stand-in for the user unit registry and its unit files.
case "$*" in
  "--user list-unit-files --no-legend --no-pager")
    [ "${STUB_FAIL:-}" != list ] || exit 1
    printf '%s\\n' 'wallarium.service enabled enabled' 'another.service static -'
    ;;
  "--user cat --no-pager -- wallarium.service") printf '%s\\n' '# installed unit' ;;
  "--user cat --no-pager -- another.service")
    [ "${STUB_FAIL:-}" != cat ] || exit 1
    printf '%s\\n' "${STUB_UNIT_TEXT:-}"
    ;;
  *) exit 1 ;;
esac
"""


def marker(version, kind=KIND):
    return (json.dumps({"kind": kind, "version": version}, sort_keys=True, separators=(",", ":"))
            + "\n").encode()


class DropStalePackagePrefix(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir, ignore_errors=True)
        self.home = self.dir / "home"
        self.data = self.home / ".local/share"
        self.prefix = self.data / "wallarium/package"
        self.proc = self.dir / "proc"
        self.proc.mkdir()
        stubs = self.dir / "stubs"
        stubs.mkdir()
        systemctl = stubs / "systemctl"
        systemctl.write_text(STUB_SYSTEMCTL)
        systemctl.chmod(0o755)
        self.env = {"HOME": str(self.home), "XDG_DATA_HOME": str(self.data),
                    "WLR_DROP_PREFIX_PROC": str(self.proc), "PATH": f"{stubs}:/usr/bin:/bin", "LANG": "C"}

    def abandoned(self, version=1):
        """What the user's 16.11 install left: marker, lock, empty releases/, a stage in .staging/."""
        stage = self.prefix / ".staging/13a4df85a7464f788c5043afa9732de0"
        for name in ("bin", "share", "support"):
            (stage / name).mkdir(parents=True)
        (stage / "bin/wallarium").write_bytes(b"\x7fELF")
        (stage / "manifest.json").write_text("{}\n")
        (self.prefix / "releases").mkdir()
        (self.prefix / "package.json").write_bytes(marker(version))
        (self.prefix / ".package.lock").write_bytes(b"")
        for path in (self.prefix, *self.prefix.rglob("*")):
            path.chmod(0o700 if path.is_dir() else 0o600)

    def run_script(self, *args):
        return subprocess.run([str(SCRIPT), *args], env=self.env, capture_output=True, text=True,
                              timeout=60, check=False)

    def assert_refused(self, result, pattern):
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertRegex(result.stderr, pattern)
        self.assertTrue((self.prefix / "package.json").exists(), "nothing removed")
        self.assertTrue((self.prefix / ".staging").exists(), "nothing removed")

    def test_abandoned_prefix_is_removed(self):
        self.abandoned()
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.prefix.exists())
        self.assertIn(f"removed {self.prefix}", result.stdout)

    def test_version_2_marker_and_explicit_path_are_accepted(self):
        self.abandoned(version=2)
        result = self.run_script(str(self.prefix))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.prefix.exists())

    def test_dry_run_removes_nothing(self):
        self.abandoned()
        result = self.run_script("--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((self.prefix / ".staging/13a4df85a7464f788c5043afa9732de0/manifest.json").exists())
        self.assertIn("dry-run", result.stdout)

    def test_missing_prefix_is_already_removed(self):
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("already removed", result.stdout)

    def test_published_release_refuses(self):
        self.abandoned()
        (self.prefix / "releases/test-01").mkdir()
        self.assert_refused(self.run_script(), "releases/ is not empty")
        self.assertTrue((self.prefix / "releases/test-01").exists())

    def test_foreign_marker_refuses(self):
        self.abandoned()
        for data in (marker(1, kind="something-else"), marker(3), b"not json\n"):
            with self.subTest(data=data):
                (self.prefix / "package.json").write_bytes(data)
                self.assert_refused(self.run_script(), "package.json is not")

    def test_unexpected_entry_refuses(self):
        self.abandoned()
        (self.prefix / "current").write_text("test-01\n")
        self.assert_refused(self.run_script(), "unexpected entry: current")

    def test_regular_staging_file_refuses(self):
        self.abandoned()
        staging = self.prefix / ".staging"
        shutil.rmtree(staging)
        data = b"user data\x00\n"
        staging.write_bytes(data)
        self.assert_refused(self.run_script(), r"\.staging is not a directory")
        self.assertEqual(staging.read_bytes(), data)

    def test_symlink_prefix_refuses(self):
        self.abandoned()
        moved = self.dir / "elsewhere"
        self.prefix.rename(moved)
        self.prefix.symlink_to(moved)
        stage = moved / ".staging"
        for suffix in ("", "/", "/."):
            with self.subTest(suffix=suffix):
                result = self.run_script(str(self.prefix) + suffix)
                self.assert_refused(result, "symlink")
                self.assertTrue((moved / "package.json").is_file())
                self.assertTrue(stage.is_dir())

    def test_symlink_prefix_component_refuses(self):
        self.abandoned()
        alias = self.dir / "product"
        alias.symlink_to(self.prefix.parent, target_is_directory=True)
        self.assert_refused(self.run_script(str(alias / self.prefix.name)), "symlink")
        self.assert_refused(self.run_script(f"{alias}/../{self.prefix.name}"), "symlink")

    def test_missing_flock_refuses(self):
        self.abandoned()
        commands = self.dir / "without-flock"
        commands.mkdir()
        for name in ("bash", "id", "readlink", "stat"):
            (commands / name).symlink_to(shutil.which(name))
        self.env["PATH"] = str(commands)
        self.assert_refused(self.run_script(), "flock not found")

    def test_missing_systemctl_refuses(self):
        self.abandoned()
        commands = self.dir / "without-systemctl"
        commands.mkdir()
        for name in ("bash", "id", "readlink", "stat", "flock", "cat", "cmp", "find", "sed",
                     "realpath", "grep", "du", "cut", "rm"):
            (commands / name).symlink_to(shutil.which(name))
        self.env["PATH"] = str(commands)
        self.assert_refused(self.run_script(), "systemctl not found; user units cannot be checked")

    def test_package_marker_must_have_exact_name_and_be_a_regular_file(self):
        self.abandoned()
        name = ".package-marker-" + "a" * 32
        for marker_name in (".package-marker-backup", name):
            with self.subTest(marker_name=marker_name):
                entry = self.prefix / marker_name
                entry.mkdir()
                payload = entry / "keep"
                payload.write_text("untouched")
                self.assert_refused(self.run_script(), "invalid package marker")
                self.assertEqual(payload.read_text(), "untouched")
                shutil.rmtree(entry)
        entry = self.prefix / name
        entry.symlink_to(self.prefix / "package.json")
        self.assert_refused(self.run_script(), "invalid package marker")
        entry.unlink()
        entry.touch()
        result = self.run_script("--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_launcher_reference_refuses(self):
        self.abandoned()
        launcher = self.home / ".local/bin/wallarium-session"
        launcher.parent.mkdir(parents=True)
        launcher.write_text(f'#!/bin/sh\nexec "{self.prefix}/releases/x/bin/wallarium" "$@"\n')
        self.assert_refused(self.run_script(), "referenced by .*wallarium-session")

    def test_install_json_reference_refuses(self):
        self.abandoned()
        install = self.data / "wallarium/install.json"
        install.write_text(json.dumps({"engine": f"{self.prefix}/current/bin/wallarium"}))
        self.assert_refused(self.run_script(), "referenced by .*install.json")

    def test_dangling_launcher_and_install_json_symlinks_refuse(self):
        self.abandoned()
        launcher = self.home / ".local/bin/wallarium-session"
        launcher.parent.mkdir(parents=True)
        install = self.data / "wallarium/install.json"
        for path in (launcher, install):
            with self.subTest(path=path):
                path.symlink_to(os.path.relpath(self.prefix / ".staging/missing", path.parent))
                self.assert_refused(self.run_script(), rf"referenced by .*{path.name} .*resolves to")
                path.unlink()

    def test_user_unit_reference_refuses(self):
        self.abandoned()
        unit = self.home / ".config/systemd/user/wallarium.service"
        unit.parent.mkdir(parents=True)
        unit.write_text(f"[Service]\nExecStart={self.prefix}/current/bin/wallarium\n")
        self.assert_refused(self.run_script(), "referenced by .*wallarium.service")

    def test_other_unit_in_xdg_config_home_refuses(self):
        self.abandoned()
        config = self.dir / "custom-config"
        self.env["XDG_CONFIG_HOME"] = str(config)
        unit = config / "systemd/user/another.service.d/override.conf"
        unit.parent.mkdir(parents=True)
        unit.write_text(f"[Service]\nExecStart={self.prefix}/.staging/engine\n")
        self.assert_refused(self.run_script(), "referenced by .*another.service.d/override.conf")

    def test_unit_reference_in_runtime_early_generator_refuses(self):
        self.abandoned()
        runtime = self.dir / "runtime"
        self.env["XDG_RUNTIME_DIR"] = str(runtime)
        unit = runtime / "systemd/generator.early/another.service"
        unit.parent.mkdir(parents=True)
        unit.write_text(f"[Service]\nWorkingDirectory={self.prefix}/.staging\n")
        self.assert_refused(self.run_script(), r"referenced by .*systemd/generator\.early/another\.service")

    def test_unit_symlink_into_prefix_refuses(self):
        self.abandoned()
        target = self.prefix / ".staging/another.service"
        target.write_text("[Service]\nExecStart=/bin/true\n")
        unit = self.home / ".config/systemd/user/default.target.wants/another.service"
        unit.parent.mkdir(parents=True)
        unit.symlink_to(os.path.relpath(target, unit.parent))
        self.assert_refused(self.run_script(), "referenced by .*another.service .*resolves to")
        self.assertTrue(target.is_file())

    def test_unit_reference_in_symlinked_directory_refuses(self):
        self.abandoned()
        actual = self.dir / "external-units"
        actual.mkdir()
        (actual / "timer.conf").write_text(f"WorkingDirectory={self.prefix}/.staging\n")
        dropins = self.home / ".config/systemd/user/another.service.d"
        dropins.parent.mkdir(parents=True)
        dropins.symlink_to(actual, target_is_directory=True)
        self.assert_refused(self.run_script(), "referenced by .*another.service.d/timer.conf")

    def test_unreadable_unit_file_refuses(self):
        self.abandoned()
        unit = self.home / ".config/systemd/user/another.service"
        unit.parent.mkdir(parents=True)
        unit.write_text("[Service]\nExecStart=/bin/true\n")
        # Force grep's read-error status regardless of the test runner's permissions.
        grep = self.dir / "stubs/grep"
        grep.write_text('''#!/bin/sh
for arg in "$@"; do
    case "$arg" in */.config/systemd/user/another.service) exit 2 ;; esac
done
exec /usr/bin/grep "$@"
''')
        grep.chmod(0o755)
        self.assert_refused(self.run_script(), "cannot read user unit file .*another.service")

    def test_systemctl_unit_reference_refuses(self):
        self.abandoned()
        self.env["STUB_UNIT_TEXT"] = f"ExecStart={self.prefix}/current/bin/wallarium"
        self.assert_refused(self.run_script(), "systemctl --user cat another.service")

    def test_systemctl_errors_refuse(self):
        self.abandoned()
        for operation, message in (("list", "list-unit-files"), ("cat", "cat another.service")):
            with self.subTest(operation=operation):
                self.env["STUB_FAIL"] = operation
                self.assert_refused(self.run_script(), f"systemctl --user {message} failed")

    def test_similar_path_is_not_a_reference(self):
        self.abandoned()
        install = self.data / "wallarium/install.json"
        install.write_text(json.dumps({"engine": f"{self.prefix}-other/bin/wallarium"}))
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_process_cwd_inside_prefix_refuses(self):
        self.abandoned()
        stage = self.prefix / ".staging/13a4df85a7464f788c5043afa9732de0"
        process = self.proc / "12345"
        process.mkdir()
        (process / "exe").symlink_to("/bin/sh")
        (process / "cwd").symlink_to(stage)
        (process / "maps").touch()
        self.assert_refused(self.run_script(), "process 12345 cwd")

    def test_process_with_unreadable_entries_is_skipped(self):
        if os.geteuid() == 0:
            self.skipTest("root bypasses process directory permissions")
        self.abandoned()
        process = self.proc / "12345"
        process.mkdir()
        (process / "exe").symlink_to("/bin/sh")
        (process / "cwd").symlink_to(self.home)
        (process / "maps").touch()
        (process / "comm").write_text("systemd\n")
        self.addCleanup(process.chmod, process.stat().st_mode & 0o777)
        process.chmod(0o000)

        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.prefix.exists())
        process_messages = [line for line in result.stderr.splitlines() if "12345" in line]
        self.assertEqual(process_messages, ["skipped process 12345 (?): exe cwd maps not readable"])

    def test_process_without_exe_link_is_skipped(self):
        self.abandoned()
        process = self.proc / "12345"
        process.mkdir()
        (process / "maps").touch()

        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(self.prefix.exists())
        self.assertNotIn("cannot inspect", result.stderr)
        self.assertNotIn("12345", result.stderr)

    def test_unreadable_maps_of_live_process_refuse(self):
        self.abandoned()
        process = self.proc / "12345"
        process.mkdir()
        (process / "exe").symlink_to("/bin/sh")
        (process / "cwd").symlink_to(self.home)
        # Reading a directory as a file fails even when the test runner is root.
        (process / "maps").mkdir()
        self.assert_refused(self.run_script(), "cannot inspect process 12345")

    def test_busy_lock_refuses(self):
        self.abandoned()
        (self.prefix / "releases/published").mkdir()
        with open(self.prefix / ".package.lock", "rb") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.assert_refused(self.run_script(), "lock is held")

    def test_missing_lock_file_refuses(self):
        self.abandoned()
        lock = self.prefix / ".package.lock"
        lock.unlink()
        self.assert_refused(self.run_script(),
                            r"\.package\.lock is missing; the retired installer's lock cannot be taken")
        self.assertFalse(lock.exists())


if __name__ == "__main__":
    unittest.main()
