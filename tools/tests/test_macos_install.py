"""packaging/macos/install.sh and uninstall.sh on a fake HOME with fake macOS tools.

Nothing here touches a real installation or service: HOME is a temporary directory, and uname,
sw_vers, xcode-select, cargo, rustup, codesign, xattr and launchctl are scripts that log their
arguments. PATH holds only those fakes and links to an allowlist of ordinary tools that macOS
has too, so a script that starts using another tool fails here first.
"""

import json
import os
from pathlib import Path
import plistlib
import shutil
import stat
import subprocess
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[2]
MACOS = REPO / "packaging" / "macos"
INSTALL = MACOS / "install.sh"
UNINSTALL = MACOS / "uninstall.sh"
LABEL = "local.wallarium.manager"
BINARIES = ("wallarium", "wlr-shader-worker", "wlr-script-worker", "wallarium-picker")
LAUNCHER = "wallarium-session"
# Tools the scripts may use besides the fakes; all of them exist on macOS as well.
ALLOWED = ("bash", "sh", "cat", "chmod", "cp", "date", "dirname", "find", "git", "grep", "id",
           "mkdir", "mktemp", "mv", "od", "rm", "rmdir", "sed", "sleep", "tail", "tr", "head", "env",
           "basename")
# Mach-O 64-bit magic (cf fa ed fe) and CPU type arm64 (0x0100000c), little-endian.
ARM64 = bytes.fromhex("cffaedfe0c000001")
X86_64 = bytes.fromhex("cffaedfe07000001")

FAKE_UNAME = """#!/bin/sh
echo "uname $*" >> "$LOG"
case "$1" in -s) echo "${FAKE_OS:-Darwin}" ;; -m) echo "${FAKE_ARCH:-arm64}" ;; *) echo Darwin ;; esac
"""
FAKE_SW_VERS = """#!/bin/sh
echo "sw_vers $*" >> "$LOG"
echo "${FAKE_MACOS:-14.5}"
"""
FAKE_XCODE_SELECT = """#!/bin/sh
echo "xcode-select $*" >> "$LOG"
[ -z "${FAKE_NO_CLT:-}" ] || exit 2
echo /Library/Developer/CommandLineTools
"""
FAKE_RUSTUP = """#!/bin/sh
echo "rustup $*" >> "$LOG"
"""
# Writes every --bin into $CARGO_TARGET_DIR/release: the Mach-O header, then the build number,
# so a test can tell which build is installed.
FAKE_CARGO = """#!/bin/sh
echo "cargo $* RUSTC_WRAPPER=${RUSTC_WRAPPER-<unset>} cwd=$(pwd)" >> "$LOG"
n=$(cat "$FAKE_STATE/builds" 2>/dev/null || echo 0); n=$((n + 1)); echo "$n" > "$FAKE_STATE/builds"
out="$CARGO_TARGET_DIR/release"; mkdir -p "$out"
next=
for arg in "$@"; do
  if [ "$next" = bin ]; then
    printf "$FAKE_MAGIC\\n" > "$out/$arg"; echo "build $n" >> "$out/$arg"; chmod 755 "$out/$arg"
  fi
  next=; [ "$arg" = --bin ] && next=bin
done
exit 0
"""
FAKE_CODESIGN = """#!/bin/sh
echo "codesign $*" >> "$LOG"
"""
FAKE_XATTR = """#!/bin/sh
echo "xattr $*" >> "$LOG"
"""
# Services by label: one is loaded while $FAKE_STATE/loaded.<label> exists. bootout records which
# build of the engine was installed at that moment.
FAKE_LAUNCHCTL = """#!/bin/sh
echo "launchctl $*" >> "$LOG"
case "$1" in
  print) [ -f "$FAKE_STATE/loaded.${2##*/}" ] || { echo "Could not find service" >&2; exit 113; }
         echo "state = running" ;;
  bootstrap) label=$(basename "$3" .plist)
             [ ! -f "$FAKE_STATE/loaded.$label" ] || { echo "Bootstrap failed: 5: Input/output error" >&2; exit 5; }
             cp "$3" "$FAKE_STATE/loaded.$label" ;;
  bootout) [ -f "$FAKE_STATE/loaded.${2##*/}" ] || exit 3
           echo "bootout-sees ${2##*/} $(tail -n 1 "$INSTALLED_ENGINE" 2>/dev/null)" >> "$LOG"
           rm -f "$FAKE_STATE/loaded.${2##*/}" ;;
esac
"""
# The launcher's tools at run time, logged: getconf answers the per-user temporary directory.
FAKE_GETCONF = """#!/bin/sh
echo "getconf $*" >> "$LOG"
[ "$1" = DARWIN_USER_TEMP_DIR ] && echo "$FAKE_TMP/"
"""


class MacInstall(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(self.cleanup)
        self.home = self.dir / "home"
        self.home.mkdir(mode=0o755)
        self.home.chmod(0o755)
        self.state = self.dir / "state"
        self.state.mkdir()
        self.target = self.dir / "target"
        self.bin = self.dir / "fakebin"
        self.bin.mkdir()
        for name, text in (("uname", FAKE_UNAME), ("sw_vers", FAKE_SW_VERS),
                           ("xcode-select", FAKE_XCODE_SELECT), ("rustup", FAKE_RUSTUP),
                           ("cargo", FAKE_CARGO), ("codesign", FAKE_CODESIGN),
                           ("xattr", FAKE_XATTR), ("launchctl", FAKE_LAUNCHCTL)):
            (self.bin / name).write_text(text)
            (self.bin / name).chmod(0o755)
        for name in ALLOWED:
            found = shutil.which(name, path="/usr/bin:/bin")
            self.assertIsNotNone(found, name)
            (self.bin / name).symlink_to(found)
        self.log = self.dir / "log"
        self.prefix = self.home / "Applications" / "Wallarium"
        self.plist = self.home / "Library" / "LaunchAgents" / f"{LABEL}.plist"
        self.install_json = self.home / ".local" / "share" / "wallarium" / "install.json"
        self.logs = self.home / "Library" / "Logs" / "wallarium"
        self.support = self.home / "Library" / "Application Support" / "wallarium"
        self.env = {"PATH": str(self.bin), "HOME": str(self.home), "LOG": str(self.log),
                    "FAKE_STATE": str(self.state), "CARGO_TARGET_DIR": str(self.target),
                    "FAKE_MAGIC": "".join(f"\\{b:03o}" for b in ARM64),
                    "INSTALLED_ENGINE": str(self.prefix / "bin" / "wallarium")}

    def cleanup(self):
        for root, dirs, _ in os.walk(self.dir):
            for name in dirs:
                os.chmod(os.path.join(root, name), 0o755)
        shutil.rmtree(self.dir)

    def run_script(self, script, *args, **env):
        result = subprocess.run(["/bin/bash", str(script), *args], env={**self.env, **env},
                                capture_output=True, text=True, timeout=60)
        lines = self.log.read_text().splitlines() if self.log.exists() else []
        self.log.unlink(missing_ok=True)
        return result, lines

    def install(self, *args, **env):
        result, lines = self.run_script(INSTALL, *args, **env)
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        return result, lines

    def mode(self, path):
        return stat.S_IMODE(path.lstat().st_mode)

    @staticmethod
    def index(lines, prefix):
        for number, line in enumerate(lines):
            if line.startswith(prefix):
                return number
        raise AssertionError(f"no line starting with {prefix!r} in {lines}")

    # ---------------------------------------------------------------- install

    def test_install_lays_out_signs_and_bootstraps_the_manager_agent(self):
        _, lines = self.install()
        bin_dir = self.prefix / "bin"
        self.assertEqual(self.mode(self.prefix), 0o755)
        self.assertEqual(self.mode(bin_dir), 0o755)
        self.assertEqual(sorted(p.name for p in bin_dir.iterdir()), sorted(BINARIES + (LAUNCHER,)))
        for name in BINARIES:
            self.assertEqual(self.mode(bin_dir / name), 0o755, name)
            self.assertTrue((bin_dir / name).read_bytes().startswith(ARM64), name)
        self.assertEqual(self.mode(bin_dir / LAUNCHER), 0o755)
        release = json.loads((self.prefix / "release.json").read_text())
        self.assertEqual(sorted(release["binaries"]), sorted(BINARIES))

        cargo = lines[self.index(lines, "cargo ")]
        self.assertIn("build --release --locked -p wlr-app -p wlr-shader-worker -p wlr-script -p wlr-gui "
                      "--bin wallarium --bin wlr-shader-worker --bin wlr-script-worker "
                      "--bin wallarium-picker", cargo)
        self.assertIn(f"cwd={REPO}", cargo)
        signed = [line for line in lines if line.startswith("codesign ")]
        self.assertEqual(len(signed), len(BINARIES), lines)
        for line, name in zip(signed, BINARIES):
            self.assertRegex(line, rf"^codesign --force --sign - .*/{name}$")
        self.assertTrue(any(line.startswith("xattr -dr com.apple.quarantine ") for line in lines))
        # Order: build, sign, then the agent.
        self.assertLess(self.index(lines, "cargo "), self.index(lines, "codesign "))
        self.assertLess(self.index(lines, "codesign "), self.index(lines, "launchctl bootstrap"))
        uid = os.getuid()
        self.assertIn(f"launchctl bootstrap gui/{uid} {self.plist}", lines)

        self.assertEqual(self.mode(self.plist), 0o644)
        with self.plist.open("rb") as stream:
            agent = plistlib.load(stream)
        self.assertEqual(agent, {
            "Label": LABEL,
            "ProgramArguments": [str(bin_dir / LAUNCHER)],
            "RunAtLoad": True,
            "KeepAlive": {"SuccessfulExit": False},
            "ThrottleInterval": 10,
            "ExitTimeOut": 30,
            "ProcessType": "Interactive",
            "LimitLoadToSessionType": "Aqua",
            "StandardOutPath": str(self.logs / "engine.out.log"),
            "StandardErrorPath": str(self.logs / "engine.err.log"),
            "EnvironmentVariables": {"RUST_BACKTRACE": "1"},
        })
        self.assertEqual(self.mode(self.logs), 0o700)

        self.assertEqual(self.mode(self.install_json), 0o600)
        self.assertEqual(json.loads(self.install_json.read_text()), {
            "version": 2, "service_unit": LABEL,
            "launcher": str(bin_dir / LAUNCHER),
            "engine": str(bin_dir / "wallarium"),
            "workers": {"shader": str(bin_dir / "wlr-shader-worker"),
                        "script": str(bin_dir / "wlr-script-worker")}})

    def run_launcher(self, **env):
        """Runs the installed launcher with a stand-in engine that logs its arguments."""
        engine = self.prefix / "bin" / "wallarium"
        engine.write_text('#!/bin/sh\necho "engine $*" >> "$LOG"\n')
        engine.chmod(0o755)
        (self.bin / "getconf").write_text(FAKE_GETCONF)
        (self.bin / "getconf").chmod(0o755)
        result, lines = self.run_script(self.prefix / "bin" / LAUNCHER, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        return [line.split()[1:] for line in lines if line.startswith("engine ")], lines

    def test_launcher_serves_with_a_new_state_dir_on_every_start(self):
        self.install()
        tmp = self.dir / "T"
        tmp.mkdir(mode=0o700)
        gui_lock = tmp / "wallarium" / "gui.lock"
        gui_lock.parent.mkdir()
        gui_lock.touch()
        memory = self.support / "manager"
        first, _ = self.run_launcher(TMPDIR=f"{tmp}/")
        second, _ = self.run_launcher(TMPDIR=f"{tmp}/")
        runs = tmp / "wallarium-store"
        for call in (first, second):
            self.assertEqual(len(call), 1, call)
            self.assertEqual(call[0][:3], ["manager", "serve", "--state-dir"])
            self.assertEqual(call[0][4:], ["--intent-dir", *str(memory).split()])
            self.assertEqual(Path(call[0][3]).parent, runs)
            self.assertRegex(Path(call[0][3]).name, r"^[A-Za-z0-9]{8}$")
        self.assertNotEqual(first[0][3], second[0][3], "a new state directory per start")
        # The earlier start's directory is gone; only the current one is left.
        self.assertEqual(sorted(p.name for p in runs.iterdir()), [Path(second[0][3]).name])
        self.assertTrue(gui_lock.is_file())
        self.assertEqual(self.mode(runs), 0o700)
        self.assertEqual(self.mode(Path(second[0][3])), 0o700)
        self.assertEqual(self.mode(memory), 0o700)

    def test_launcher_without_tmpdir_takes_the_per_user_directory_from_getconf(self):
        self.install()
        tmp = self.dir / "T"
        tmp.mkdir(mode=0o700)
        calls, lines = self.run_launcher(FAKE_TMP=str(tmp))
        self.assertIn("getconf DARWIN_USER_TEMP_DIR", lines)
        self.assertEqual(Path(calls[0][3]).parent, tmp / "wallarium-store")

    def test_reinstall_boots_the_old_agent_out_before_replacing_binaries(self):
        self.install()
        _, lines = self.install()
        uid = os.getuid()
        # The old service went down while build 1 was still installed, then build 2 came up.
        self.assertIn(f"bootout-sees {LABEL} build 1", lines)
        self.assertLess(self.index(lines, f"launchctl bootout gui/{uid}/{LABEL}"),
                        self.index(lines, "launchctl bootstrap"))
        self.assertTrue((self.prefix / "bin" / "wallarium").read_text(errors="replace")
                        .endswith("build 2\n"))
        self.assertEqual(sorted(p.name for p in self.prefix.iterdir()), ["bin", "release.json"])

    def test_no_build_installs_what_is_already_built(self):
        self.install()
        _, lines = self.install("--no-build")
        self.assertFalse(any(line.startswith("cargo ") for line in lines))
        self.assertTrue((self.prefix / "bin" / "wlr-script-worker").read_text(errors="replace")
                        .endswith("build 1\n"))

    def test_build_preserves_rustc_wrapper_environment(self):
        _, lines = self.install()
        self.assertIn("RUSTC_WRAPPER=<unset> ", lines[self.index(lines, "cargo ")])
        _, lines = self.install(RUSTC_WRAPPER="custom-wrapper")
        self.assertIn("RUSTC_WRAPPER=custom-wrapper ", lines[self.index(lines, "cargo ")])

    # ---------------------------------------------------------------- refusals

    def assert_refused(self, result, text):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(text, result.stderr)
        self.assertFalse((self.home / "Applications").exists())
        self.assertFalse((self.home / "Library").exists())
        self.assertFalse(self.install_json.exists())

    def test_refuses_other_systems_and_intel(self):
        result, _ = self.run_script(INSTALL, FAKE_OS="Linux")
        self.assert_refused(result, "macOS only")
        result, _ = self.run_script(INSTALL, FAKE_ARCH="x86_64")
        self.assert_refused(result, "Apple Silicon (arm64) only")
        result, _ = self.run_script(INSTALL, FAKE_MACOS="13.6")
        self.assert_refused(result, "macOS 14 or newer")

    def test_refuses_missing_command_line_tools(self):
        result, lines = self.run_script(INSTALL, FAKE_NO_CLT="1")
        self.assert_refused(result, "xcode-select --install")
        self.assertFalse(any(line.startswith("cargo ") for line in lines))

    def test_refuses_a_build_that_is_not_arm64(self):
        result, _ = self.run_script(INSTALL, FAKE_MAGIC="".join(f"\\{b:03o}" for b in X86_64))
        self.assert_refused(result, "not an arm64 Mach-O executable")

    def test_refuses_a_group_writable_home_before_changing_anything(self):
        self.home.chmod(0o775)
        result, lines = self.run_script(INSTALL)
        self.assert_refused(result, "writable by group or others")
        self.assertFalse(any(line.startswith(("codesign", "launchctl")) for line in lines))

    def test_refuses_a_home_the_launcher_could_not_quote(self):
        home = self.dir / "a$b"
        home.mkdir(mode=0o755)
        result, lines = self.run_script(INSTALL, HOME=str(home))
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("must not contain", result.stderr)
        self.assertFalse(any(line.startswith(("cargo ", "launchctl")) for line in lines))

    def test_refuses_unknown_options(self):
        for args in (["--bogus"], ["--scene", "/x"]):
            result, lines = self.run_script(INSTALL, *args)
            self.assert_refused(result, "unknown option")
            self.assertFalse(any(line.startswith("cargo ") for line in lines), args)

    # ---------------------------------------------------------------- uninstall

    def test_uninstall_removes_the_installation_and_keeps_user_data(self):
        self.install()
        memory = self.support / "manager"
        memory.mkdir(parents=True)
        settings = self.support / "config.toml"
        settings.write_text("[monitor.any]\n")
        tmp = self.dir / "T"
        (tmp / "wallarium-store" / "abcdefgh").mkdir(parents=True)
        self.logs.joinpath("engine.out.log").write_text("log")
        result, lines = self.run_script(UNINSTALL, TMPDIR=f"{tmp}/")
        self.assertEqual(result.returncode, 0, result.stderr)
        uid = os.getuid()
        self.assertIn(f"launchctl bootout gui/{uid}/{LABEL}", lines)
        self.assertFalse(self.plist.exists())
        self.assertFalse(self.prefix.exists())
        self.assertFalse((tmp / "wallarium-store").exists())
        self.assertTrue((self.home / "Applications").is_dir())
        self.assertFalse(self.install_json.exists())
        self.assertFalse(self.install_json.parent.exists())
        self.assertTrue(self.logs.joinpath("engine.out.log").exists())
        self.assertTrue(memory.is_dir())
        self.assertEqual(settings.read_text(), "[monitor.any]\n")

    def test_uninstall_purge_also_removes_logs_settings_and_caches(self):
        self.install()
        caches = self.home / "Library" / "Caches" / "wallarium"
        for path in (self.support, caches, self.logs):
            path.mkdir(parents=True, exist_ok=True)
        result, _ = self.run_script(UNINSTALL, "--purge")
        self.assertEqual(result.returncode, 0, result.stderr)
        for path in (self.support, caches, self.logs, self.prefix, self.install_json):
            self.assertFalse(path.exists(), path)

    def test_uninstall_leaves_a_foreign_install_json_and_is_repeatable(self):
        self.install()
        foreign = '{"version":1,"service_unit":null,"engine":"/opt/x/wallarium"}\n'
        self.install_json.write_text(foreign)
        result, _ = self.run_script(UNINSTALL)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.install_json.read_text(), foreign)
        self.assertIn("not written by this installer", result.stdout + result.stderr)
        result, lines = self.run_script(UNINSTALL)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any(line.startswith("launchctl bootout") for line in lines))

    # ---------------------------------------------------------------- lint

    def test_scripts_are_shellcheck_clean(self):
        shellcheck = shutil.which("shellcheck")
        if shellcheck is None:
            self.skipTest("shellcheck not installed")
        result = subprocess.run([shellcheck, "--shell=bash", str(INSTALL), str(UNINSTALL)],
                                capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stdout)


if __name__ == "__main__":
    unittest.main()
