"""gui-bundle / gui-install / gui-uninstall on a fake HOME; never the live user files."""

import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

TOOL = Path(__file__).resolve().parents[1] / "package.py"
DATA = TOOL.parents[1] / "crates/wlr-gui/data"
SPEC = importlib.util.spec_from_file_location("package_gui_tool", TOOL)
package = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(package)


class FakeTray:
    """TrayControl stand-in: never the user's systemd or processes."""

    def __init__(self, running=(), active=True, fail_start=None):
        self.trays = [dict(row) for row in running]
        self.is_active = active
        self.fail_start = fail_start
        self.calls = []

    def running(self, binaries):
        self.calls.append(("running", tuple(binaries)))
        return [dict(row) for row in self.trays]

    def stop(self, tray):
        self.calls.append(("stop", tray["unit"] or tray["pid"]))
        self.trays = [row for row in self.trays if row != tray]

    def start(self, unit, binary):
        self.calls.append(("start", unit, binary))
        if self.fail_start:
            raise package.PackageError(self.fail_start)
        self.trays.append({"unit": unit, "pid": 4242, "binary": binary})

    def active(self, unit):
        self.calls.append(("active", unit))
        return self.is_active


class Untouchable:
    """A TrayControl that must not be used."""

    def __getattr__(self, name):
        raise AssertionError(f"tray control used: {name}")


USER_CONFIG = b'input {\n    keyboard { xkb { layout "us,ru"; } }\n}\n\nspawn-at-startup "/usr/bin/waybar"\n'


def snapshot(*roots):
    """Every path under the roots with its type, mode and bytes (symlinks by target)."""
    result = {}
    for root in roots:
        for folder, dirs, files in os.walk(root):
            for name in dirs + files:
                path = os.path.join(folder, name)
                info = os.lstat(path)
                if os.path.islink(path):
                    result[path] = ("link", os.readlink(path))
                elif os.path.isdir(path):
                    result[path] = ("dir", info.st_mode)
                else:
                    result[path] = ("file", info.st_mode, Path(path).read_bytes())
    return result


class GuiFixture(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="gui-install-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.home = self.root / "home"
        self.data = self.home / ".local/share"
        self.dotfiles = self.root / "dotfiles"
        self.real_config = self.dotfiles / "config.kdl"
        self.config = self.home / ".config/niri/config.kdl"
        self.config.parent.mkdir(parents=True)
        self.dotfiles.mkdir()
        self.real_config.write_bytes(USER_CONFIG)
        self.real_config.chmod(0o640)
        self.config.symlink_to(self.real_config)  # The user's config is a dotfiles symlink.
        self.release = self.make_release("rel-a")

    def make_release(self, name):
        target = self.root / ("target-" + name)
        target.mkdir()
        for binary in package.GUI_BINARIES:
            path = target / binary
            path.write_bytes(b"\x7fELF fake " + binary.encode() + name.encode())
            path.chmod(0o755)
        release = self.root / "releases" / name
        release.mkdir(parents=True)
        package.gui_bundle(str(target), str(release), str(DATA))
        (release / "release-info.json").write_text(json.dumps({"release": name}))
        return release

    def install(self, release=None, **options):
        # The real check asks the user's session bus: never from tests. Default: a watcher is there.
        options.setdefault("sni_probe", lambda environ: (True, "fake"))
        options.setdefault("tray_control", FakeTray())
        options.setdefault("environ", {"HOME": str(self.home)})
        out = io.StringIO()
        result = package.gui_install(str(release or self.release), data_home=str(self.data),
                                     niri_config=str(self.config), out=out, **options)
        return result, out.getvalue()

    def uninstall(self, **options):
        out = io.StringIO()
        options.setdefault("tray_control", FakeTray())
        result = package.gui_uninstall(data_home=str(self.data), niri_config=str(self.config), out=out, **options)
        return result, out.getvalue()


class BundleTests(GuiFixture):
    def test_bundle_carries_binaries_data_and_notices(self):
        files = {str(path.relative_to(self.release)) for path in self.release.rglob("*") if path.is_file()}
        self.assertEqual(files, {"bin/wallarium-picker", "bin/wallarium-tray", "release-info.json",
                                 *package.gui_release_files()})
        self.assertIn(b"Royalty-free", (self.release / "share/licenses/Slint-Royalty-free-2.0.md").read_bytes())
        self.assertIn(b"public domain", (self.release / "share/licenses/ksni-UNLICENSE.txt").read_bytes())
        self.assertEqual((self.release / "bin/wallarium-tray").stat().st_mode & 0o777, 0o755)

    def test_bundle_rerun_is_noop_and_release_stays_immutable(self):
        target = self.root / "target-rel-a"
        self.assertEqual(package.gui_bundle(str(target), str(self.release), str(DATA))["added"], [])
        (target / "wallarium-tray").write_bytes(b"\x7fELF rebuilt")
        with self.assertRaisesRegex(package.PackageError, "immutable"):
            package.gui_bundle(str(target), str(self.release), str(DATA))

    def test_bundle_streams_large_binaries(self):
        # A release picker with debuginfo is ~110 MB; a sparse file keeps the test fast.
        target = self.root / "target-large"
        target.mkdir()
        for binary in package.GUI_BINARIES:
            with (target / binary).open("wb") as stream:
                stream.write(b"\x7fELF large")
                stream.truncate(70 << 20)
            (target / binary).chmod(0o755)
        release = self.root / "releases" / "large"
        release.mkdir()
        package.gui_bundle(str(target), str(release), str(DATA))
        self.assertEqual((release / "bin/wallarium-picker").stat().st_size, 70 << 20)
        self.install(release)
        self.assertIn(str(release), (self.data / "applications/wallarium-picker.desktop").read_text())

    def test_bundle_rejects_non_elf_binary(self):
        target = self.root / "target-rel-a"
        (target / "wallarium-picker").write_bytes(b"#!/bin/sh\n")
        with self.assertRaisesRegex(package.PackageError, "not an ELF"):
            package.gui_bundle(str(target), str(self.root / "releases"), str(DATA))


class InstallTests(GuiFixture):
    def test_dry_run_prints_plan_and_diff_and_changes_nothing(self):
        before = snapshot(self.home, self.dotfiles)
        result, text = self.install(niri_autostart=True, dry_run=True)
        self.assertEqual(result["status"], "dry-run")
        self.assertEqual(snapshot(self.home, self.dotfiles), before)
        self.assertIn("create    " + str(self.data / "applications/wallarium-picker.desktop"), text)
        self.assertIn(f"modify    {self.config} -> {self.real_config}", text)
        self.assertIn(f'+spawn-at-startup "{self.release}/bin/wallarium-tray"', text)
        self.assertIn("dry-run: nothing changed", text)

    def test_install_points_entries_at_release_and_appends_marked_block(self):
        result, _ = self.install(niri_autostart=True)
        self.assertEqual(result["status"], "applied")
        picker = (self.data / "applications/wallarium-picker.desktop").read_text()
        self.assertIn(f"Exec={self.release}/bin/wallarium-picker %U\n", picker)
        self.assertIn(f"Exec={self.release}/bin/wallarium-picker --page settings\n", picker)
        self.assertIn(f"TryExec={self.release}/bin/wallarium-picker\n", picker)
        self.assertNotIn("Exec=wallarium-picker", picker)
        tray = (self.data / "applications/wallarium-tray.desktop").read_text()
        self.assertIn(f"Exec={self.release}/bin/wallarium-tray\n", tray)
        self.assertEqual((self.data / "icons/hicolor/scalable/apps/wallarium.svg").read_bytes(),
                         (DATA / "wallarium.svg").read_bytes())
        self.assertTrue((self.data / "icons/hicolor/48x48/apps/wallarium.png").is_file())
        plasma = self.data / "plasma/wallpapers/io.github.wallarium"
        self.assertEqual(json.loads((plasma / "metadata.json").read_text())["KPlugin"]["Id"], plasma.name)
        for name in ("main.qml", "Announce.qml"):
            self.assertTrue((plasma / "contents/ui" / name).is_file(), name)
        self.assertTrue((plasma / "contents/config/main.xml").is_file())
        self.assertTrue(self.config.is_symlink(), "the dotfiles symlink must survive")
        config = self.real_config.read_bytes()
        self.assertTrue(config.startswith(USER_CONFIG))
        self.assertEqual(config[len(USER_CONFIG):].decode(), package.niri_block(f"{self.release}/bin/wallarium-tray"))
        self.assertEqual(self.real_config.stat().st_mode & 0o777, 0o640)

    def test_niri_block_is_idempotent_and_replaced_not_duplicated(self):
        self.install(niri_autostart=True)
        first = self.real_config.read_bytes()
        result, text = self.install(niri_autostart=True)
        self.assertEqual(result["status"], "unchanged")
        self.assertIn("nothing to change", text)
        self.assertEqual(self.real_config.read_bytes(), first)
        newer = self.make_release("rel-b")
        self.install(newer, niri_autostart=True)
        config = self.real_config.read_text()
        self.assertEqual(config.count(package.NIRI_BEGIN), 1)
        self.assertEqual(config.count("spawn-at-startup"), 2)  # waybar + one tray.
        self.assertIn(f'spawn-at-startup "{newer}/bin/wallarium-tray"', config)
        self.assertNotIn(str(self.release) + "/", config)

    def test_update_without_flag_moves_existing_block_to_new_release(self):
        self.install(niri_autostart=True)
        newer = self.make_release("rel-b")
        result, text = self.install(newer)
        self.assertEqual(result["status"], "applied")
        config = self.real_config.read_text()
        self.assertEqual(config.count(package.NIRI_BEGIN), 1)
        self.assertIn(f'spawn-at-startup "{newer}/bin/wallarium-tray"', config)
        self.assertNotIn(str(self.release) + "/", config)
        self.assertIn("niri autostart block moved", text)

    def test_autostarted_tray_waits_for_the_panel(self):
        # At login the panel takes the StatusNotifierWatcher name seconds after niri starts the tray.
        self.install(niri_autostart=True)
        self.assertIn(f'spawn-at-startup "{self.release}/bin/wallarium-tray" "--wait-for-host" "300"\n',
                      self.real_config.read_text())

    def test_block_of_the_same_release_without_the_wait_is_updated(self):
        self.install(niri_autostart=True)
        wanted = self.real_config.read_bytes()
        self.real_config.write_bytes(wanted.replace(b' "--wait-for-host" "300"', b""))
        self.assertNotEqual(self.real_config.read_bytes(), wanted)
        result, _ = self.install()
        self.assertEqual(result["status"], "applied")
        self.assertEqual(self.real_config.read_bytes(), wanted)
        self.assertEqual(self.install()[0]["status"], "unchanged")

    def test_block_in_the_middle_is_replaced_in_place(self):
        self.real_config.write_bytes(b"a\n" + package.niri_block("/old/bin/wallarium-tray").encode() + b"z\n")
        self.install(niri_autostart=True)
        self.assertEqual(self.real_config.read_text(),
                         "a\n" + package.niri_block(f"{self.release}/bin/wallarium-tray") + "z\n")

    def test_without_flag_config_is_untouched_and_note_printed(self):
        result, text = self.install()
        self.assertEqual(result["status"], "applied")
        self.assertEqual(self.real_config.read_bytes(), USER_CONFIG)
        self.assertNotIn(str(self.real_config), text.split("note:")[0])
        self.assertIn("add it with --niri-autostart", text)

    def test_missing_niri_config_is_reported_and_nothing_is_created(self):
        self.config.unlink()
        before = snapshot(self.home, self.dotfiles)
        with self.assertRaisesRegex(package.PackageError, "niri config not found.*nothing changed"):
            self.install(niri_autostart=True)
        self.assertEqual(snapshot(self.home, self.dotfiles), before)
        self.assertFalse(self.config.exists())
        result, text = self.install()
        self.assertEqual(result["status"], "applied")
        self.assertIn("niri config not found", text)
        self.assertFalse(os.path.lexists(self.config))

    def test_damaged_markers_are_refused(self):
        self.real_config.write_bytes(USER_CONFIG + package.NIRI_BEGIN.encode() + b"\n")
        with self.assertRaisesRegex(package.PackageError, "damaged"):
            self.install(niri_autostart=True)

    def test_gui_install_writes_no_rollback_point(self):
        result, text = self.install(niri_autostart=True)
        self.assertEqual(result["status"], "applied")
        self.assertFalse((self.data / "wallarium/rollback").exists())
        self.assertNotIn("rollback", result)
        self.assertNotIn("rollback:", text)

    def test_rejects_paths_needing_quotes(self):
        with self.assertRaisesRegex(package.PackageError, "ASCII letters"):
            package.gui_install(str(self.root / "my release"), data_home=str(self.data),
                                niri_config=str(self.config), out=io.StringIO())

    def test_render_desktop_refuses_foreign_exec(self):
        with self.assertRaisesRegex(package.PackageError, "does not start with"):
            package.render_desktop(b"[Desktop Entry]\nExec=sh -c x\n", "wallarium-tray", "/r")


class UninstallTests(GuiFixture):
    def test_uninstall_after_install_restores_config_and_removes_files(self):
        self.install(niri_autostart=True)
        result, text = self.uninstall(niri_autostart=True)
        self.assertEqual(result["status"], "applied")
        self.assertIn("delete    " + str(self.data / "icons/hicolor/scalable/apps/wallarium.svg"), text)
        self.assertEqual(self.real_config.read_bytes(), USER_CONFIG)
        self.assertFalse((self.data / "applications/wallarium-picker.desktop").exists())
        self.assertFalse((self.data / "icons/hicolor/22x22/apps/wallarium.png").exists())
        self.assertFalse((self.data / "plasma/wallpapers/io.github.wallarium").exists())
        self.assertFalse((self.data / package.GUI_STATE).exists())
        self.assertTrue(self.config.is_symlink())
        self.assertFalse((self.data / "wallarium/rollback").exists())

    def test_uninstall_without_flag_keeps_block_and_leaves_foreign_files(self):
        self.install(niri_autostart=True)
        foreign = self.data / "applications/wallarium-tray.desktop"
        foreign.write_bytes(b"[Desktop Entry]\nExec=/somewhere/else\n")
        result, text = self.uninstall()
        self.assertIn("niri autostart block kept", text)
        self.assertIn("left in place", text)
        self.assertTrue(foreign.exists())
        self.assertIn(package.NIRI_BEGIN, self.real_config.read_text())

    def test_uninstall_dry_run_changes_nothing(self):
        self.install(niri_autostart=True)
        before = snapshot(self.home, self.dotfiles)
        result, text = self.uninstall(niri_autostart=True, dry_run=True)
        self.assertEqual(result["status"], "dry-run")
        self.assertIn(f"-spawn-at-startup \"{self.release}/bin/wallarium-tray\"", text)
        self.assertEqual(snapshot(self.home, self.dotfiles), before)


class ExtensionTests(GuiFixture):
    """The GNOME Shell extension, and files that a new release no longer has."""

    def setUp(self):
        super().setUp()
        self.extension = self.data / "gnome-shell/extensions/wallarium@wallarium.github.io"

    def without(self, name):
        """A release that no longer has the extension file `name`."""
        files = tuple(row for row in package.GNOME_FILES if row != name)
        return patch.object(package, "GNOME_FILES", files)

    def recorded(self):
        return json.loads((self.data / package.GUI_STATE).read_text())["files"]

    def test_lists_name_every_file_of_the_data_directories(self):
        self.assertEqual({path.name for path in (DATA / "gnome").iterdir()}, set(package.GNOME_FILES))
        self.assertEqual({"plasma/" + path.name for path in (DATA / "plasma").iterdir()}, set(package.PLASMA_FILES))
        self.assertEqual(json.loads((DATA / "gnome/metadata.json").read_text())["uuid"], self.extension.name)

    def test_plan_install_and_repeat(self):
        _, text = self.install(dry_run=True)
        for name in package.GNOME_FILES:
            self.assertIn(f"create    {self.extension / name}\n", text)
        self.assertFalse(self.extension.exists())
        self.install()
        for name in package.GNOME_FILES:
            self.assertEqual((self.extension / name).read_bytes(), (DATA / "gnome" / name).read_bytes())
            self.assertIn(str(self.extension / name), self.recorded())
        self.assertEqual(self.install()[0]["status"], "unchanged")

    def test_the_user_is_told_what_to_do_only_where_gnome_shell_is(self):
        self.assertNotIn("gnome-extensions", self.install(environ={"HOME": str(self.home), "PATH": ""})[1])
        self.uninstall()
        shell = self.root / "bin/gnome-shell"
        shell.parent.mkdir()
        shell.write_text("#!/bin/sh\n")
        shell.chmod(0o755)
        environ = {"HOME": str(self.home), "PATH": str(shell.parent)}
        command = f"gnome-extensions enable {self.extension.name}"
        def advice():
            result, text = self.install(environ=environ)
            self.assertNotIn(command, text)  # the caller says it, last
            return "\n".join(result["advice"])

        first, again = advice(), advice()
        self.assertIn(command, first)
        self.assertIn("log out and in", first)
        self.assertIn(command, again)
        self.assertNotIn("log out and in", again)
        # Interrupted after the files and before the record, which still names those of the release before.
        state = self.data / package.GUI_STATE
        value = json.loads(state.read_text())
        value["files"][str(self.extension / "extension.js")] = "0" * 64
        state.write_text(json.dumps(value))
        self.assertIn("log out and in", advice())
        self.assertNotIn("log out and in", advice())
        state.unlink()  # The first installation was interrupted.
        self.assertIn("log out and in", advice())
        # The record of 0.1.0 does not name the extension; unchanged files are those the Shell has.
        value["files"] = {path: digest for path, digest in value["files"].items() if "/gnome-shell/" not in path}
        state.write_text(json.dumps(value))
        self.assertNotIn("log out and in", advice())

    def test_files_that_an_earlier_installer_copied_are_taken_over(self):
        # Before this list existed, install.sh copied the extension and gui-install.json did not name it.
        self.install()
        state = self.data / package.GUI_STATE
        value = json.loads(state.read_text())
        value["files"] = {path: digest for path, digest in value["files"].items() if "/gnome-shell/" not in path}
        state.write_text(json.dumps(value))
        _, text = self.install()
        self.assertIn(f"unchanged {self.extension / 'extension.js'}\n", text)
        self.assertIn(str(self.extension / "extension.js"), self.recorded())
        self.uninstall()
        self.assertFalse(self.extension.exists())

    def test_a_file_the_new_release_does_not_have_is_deleted(self):
        self.install()
        gone = self.extension / "layoutFeed.js"
        with self.without(gone.name):
            _, text = self.install(dry_run=True)
            self.assertIn(f"delete    {gone}\n", text)
            self.assertTrue(gone.exists())
            self.assertEqual(self.install()[0]["status"], "applied")
            self.assertFalse(gone.exists())
            self.assertTrue((self.extension / "extension.js").exists())
            self.assertNotIn(str(gone), self.recorded())
            self.assertEqual(self.install()[0]["status"], "unchanged")

    def test_a_changed_file_the_new_release_does_not_have_stays_and_is_named(self):
        for replace in (lambda path: path.write_text("// mine\n"),
                        lambda path: (path.unlink(), path.symlink_to("/dev/null")),
                        lambda path: (path.unlink(), path.mkdir(), (path / "mine").touch())):
            self.install()
            kept = self.extension / "layoutFeed.js"
            replace(kept)
            before = snapshot(kept.parent)[str(kept)]
            with self.without(kept.name):
                _, text = self.install()
            self.assertIn(f"changed since it was installed): {kept}\n", text)
            self.assertEqual(snapshot(kept.parent)[str(kept)], before)
            shutil.rmtree(kept) if kept.is_dir() else kept.unlink()

    def test_folders_emptied_by_an_update_are_removed(self):
        self.install()
        files = {source: target for source, target in package.PLASMA_FILES.items() if "config" not in target}
        with patch.object(package, "PLASMA_FILES", files):
            self.install()
        self.assertFalse((self.data / package.PLASMA_WALLPAPER / "contents/config").exists())
        self.assertTrue((self.data / package.PLASMA_WALLPAPER / "contents/ui/main.qml").exists())

    def test_the_data_home_under_another_name_loses_nothing(self):
        self.install()
        link = self.root / "same-data"
        link.symlink_to(self.data)
        options = {"niri_config": str(self.config), "environ": {"HOME": str(self.home)}, "tray_control": FakeTray()}
        package.gui_install(str(self.release), data_home=str(link), out=io.StringIO(),
                            sni_probe=lambda environ: (True, "fake"), **options)
        for name in package.GNOME_FILES:
            self.assertTrue((self.extension / name).is_file(), name)
        self.assertTrue((self.data / package.INSTALL_FILE).is_file())
        self.uninstall()
        self.assertFalse(self.extension.exists())

    def test_a_link_to_a_whole_folder_is_replaced_and_its_target_stays(self):
        plasma = self.data / package.PLASMA_WALLPAPER
        for own, place in ((self.extension, self.extension), (plasma, plasma), (plasma, plasma / "contents/ui")):
            for dangling in (False, True):
                with self.subTest(place=place, dangling=dangling):
                    shutil.rmtree(self.data, ignore_errors=True)
                    checkout = self.root / "checkout"
                    shutil.rmtree(checkout, ignore_errors=True)
                    if not dangling:
                        checkout.mkdir()
                        for name in ("metadata.json", "main.qml", "extension.js"):
                            (checkout / name).write_text("theirs")
                    place.parent.mkdir(parents=True)
                    place.symlink_to(checkout)
                    before = snapshot(self.root / "checkout")
                    _, text = self.install(dry_run=True)
                    self.assertIn(f"unlink    {place} -> {checkout}\n", text)
                    self.assertTrue(place.is_symlink())
                    self.install()
                    self.assertFalse(place.is_symlink())
                    self.assertEqual(snapshot(self.root / "checkout"), before)
                    self.assertEqual(checkout.exists(), not dangling)
                    self.assertTrue((own / "metadata.json").is_file())
                    self.assertTrue((plasma / "contents/ui/main.qml").is_file())
                    self.assertEqual(self.install()[0]["status"], "unchanged")

    def test_a_link_in_place_of_one_file_is_replaced_and_its_target_stays(self):
        theirs = self.root / "theirs"
        for place in (self.extension / "extension.js", self.data / "applications/wallarium-picker.desktop",
                      self.data / "icons/hicolor/48x48/apps/wallarium.png"):
            with self.subTest(place=place):
                self.install()
                theirs.write_text("theirs")
                place.unlink()
                place.symlink_to(theirs)
                _, text = self.install()
                self.assertIn(f"unlink    {place} -> {theirs}\n", text)
                self.assertTrue(place.is_file() and not place.is_symlink())
                self.assertEqual(theirs.read_text(), "theirs")

    def test_links_to_the_folders_above_ours_are_written_through_and_stay(self):
        for name in (".", "gnome-shell", "gnome-shell/extensions", "plasma/wallpapers", "applications", "icons"):
            with self.subTest(name=name):
                shutil.rmtree(self.home / ".local", ignore_errors=True)
                elsewhere = self.root / "elsewhere"
                shutil.rmtree(elsewhere, ignore_errors=True)
                elsewhere.mkdir()
                link = Path(os.path.normpath(self.data / name))
                link.parent.mkdir(parents=True, exist_ok=True)
                link.symlink_to(elsewhere)
                _, text = self.install()
                self.assertNotIn("unlink", text)
                self.assertTrue(link.is_symlink())
                self.assertTrue(any(path.is_file() for path in elsewhere.rglob("*")))
                self.assertTrue((self.extension / "extension.js").is_file())
                self.assertEqual(self.install()[0]["status"], "unchanged")
                self.uninstall()
                self.assertTrue(link.is_symlink())
                self.assertEqual([path for path in elsewhere.rglob("*") if path.is_file()
                                  and path.name != ".install-lock"], [])

    def test_uninstall_leaves_a_link_and_what_it_points_at(self):
        self.install()
        checkout = self.root / "checkout"
        shutil.move(self.extension, checkout)  # the same bytes as recorded
        self.extension.symlink_to(checkout)
        before = snapshot(checkout)
        with self.without("layoutFeed.js"):
            _, text = self.uninstall()
        self.assertEqual(text.count(f"left in place (a link, not written by gui-install): {self.extension}\n"), 1)
        self.assertTrue(self.extension.is_symlink())
        self.assertEqual(snapshot(checkout), before)

    def test_refusals_come_before_the_first_change_and_check_finds_them(self):
        def blocked_folder():
            self.extension.parent.mkdir(parents=True)
            self.extension.write_text("a file")

        def blocked_file():
            (self.extension / "extension.js/sub").mkdir(parents=True)

        def read_only():
            folder = self.data / "plasma"
            folder.mkdir(parents=True)
            folder.chmod(0o555)
            self.addCleanup(lambda: folder.exists() and folder.chmod(0o755))

        for block, reason in ((blocked_folder, "not a directory"), (blocked_file, "not a regular file"),
                              (read_only, "cannot write to")):
            with self.subTest(block=block.__name__):
                if block is read_only and os.geteuid() == 0:
                    continue  # root writes everywhere
                shutil.rmtree(self.data, ignore_errors=True)
                block()
                before = snapshot(self.home)
                options = {"data_home": str(self.data), "niri_config": str(self.config),
                           "environ": {"HOME": str(self.home)}, "sni_probe": lambda environ: (True, "test")}
                with self.assertRaisesRegex(package.PackageError, reason):
                    package.gui_check(str(self.release), tray_control=Untouchable(), **options)
                with self.assertRaisesRegex(package.PackageError, reason):
                    self.install()
                after = snapshot(self.home)
                after = {path: row for path, row in after.items() if not path.startswith(str(self.data / "wallarium"))}
                self.assertEqual(after, before)

    def test_check_passes_while_the_launcher_still_names_the_old_release(self):
        launcher = self.home / ".local/bin/wallarium-session"
        launcher.parent.mkdir(parents=True)
        launcher.write_text("engine='/old/bin/wallarium'\n")
        before = snapshot(self.home)
        package.gui_check(str(self.release), data_home=str(self.data), niri_config=str(self.config),
                          environ={"HOME": str(self.home)}, tray_control=Untouchable(),
                          sni_probe=lambda environ: (True, "test"))
        self.assertEqual(snapshot(self.home), before)

    @unittest.skipIf(os.geteuid() == 0, "root writes everywhere")
    def test_check_refuses_a_read_only_niri_config_only_where_the_tray_is_set_up(self):
        self.real_config.write_text(package.niri_block("/old/bin/wallarium-tray"))
        self.dotfiles.chmod(0o555)
        self.addCleanup(self.dotfiles.chmod, 0o755)
        for present in (True, False):
            options = {"data_home": str(self.data), "niri_config": str(self.config),
                       "environ": {"HOME": str(self.home)}, "sni_probe": lambda environ: (present, "test")}
            for run in (package.gui_check, package.gui_install):
                with self.subTest(present=present, run=run.__name__):
                    if present:
                        with self.assertRaisesRegex(package.PackageError, "cannot write to"):
                            run(str(self.release), tray_control=Untouchable(), tray_restart=False, **options)
                    else:
                        run(str(self.release), tray_control=Untouchable(), tray_restart=False, **options)

    def test_uninstall_leaves_no_empty_folders_and_no_folder_of_others(self):
        (self.data / "icons/hicolor/48x48/apps").mkdir(parents=True)
        (self.data / "icons/hicolor/48x48/apps/other.png").touch()
        self.install()
        self.uninstall()
        self.assertEqual({str(path.relative_to(self.data)) for path in self.data.rglob("*")},
                         {"icons", "icons/hicolor", "icons/hicolor/48x48", "icons/hicolor/48x48/apps",
                          "icons/hicolor/48x48/apps/other.png", "wallarium", "wallarium/.install-lock"})

    def test_uninstall_deletes_the_extension_but_not_a_changed_file(self):
        self.install()
        self.uninstall()
        self.assertFalse(self.extension.exists())
        self.install()
        mine = self.extension / "extension.js"
        mine.write_text("// mine\n")
        _, text = self.uninstall()
        self.assertIn(f"left in place (not written by gui-install or changed since): {mine}", text)
        self.assertEqual([path.name for path in self.extension.iterdir()], [mine.name])

    def test_uninstall_deletes_recorded_files_it_no_longer_knows(self):
        self.install()
        with self.without("layoutFeed.js"):
            self.uninstall()
        self.assertFalse(self.extension.exists())


class InstallFileTests(GuiFixture):
    """install.json: the single source of the manager's service unit (decision `gui/unit-name-from-install-json`)."""

    def install_json(self):
        return json.loads((self.data / package.INSTALL_FILE).read_text())

    def test_install_writes_versioned_install_json_with_default_unit(self):
        result, text = self.install(environ={"HOME": str(self.home)})
        self.assertEqual(result["status"], "applied")
        self.assertEqual(self.install_json(), {
            "version": 2, "service_unit": "wallarium.service",
            "launcher": str(self.home / ".local/bin/wallarium-session")})
        self.assertIn("create    " + str(self.data / package.INSTALL_FILE), text)
        # The fake HOME has no unit file: a note, not a failure, and no guessing elsewhere.
        self.assertIn("service unit wallarium.service not found in "
                      + str(self.home / ".config/systemd/user"), text)

    def test_launcher_and_engine(self):
        self.install(environ={"HOME": str(self.home)},
                     launcher="/opt/l/session", engine="/opt/r/bin/wallarium")
        record = self.install_json()
        self.assertEqual((record["launcher"], record["engine"]), ("/opt/l/session", "/opt/r/bin/wallarium"))
        # No HOME and no engine in the release: both optional fields are omitted, not guessed.
        self.install(environ={"XDG_DATA_HOME": str(self.data), "XDG_CONFIG_HOME": str(self.home / ".config")})
        record = self.install_json()
        self.assertNotIn("launcher", record)
        self.assertNotIn("engine", record)
        # The release's own engine is recorded when present.
        (self.release / "bin").mkdir(exist_ok=True)
        (self.release / "bin/wallarium").write_bytes(b"\x7fELF")
        self.install(environ={"HOME": str(self.home)})
        self.assertEqual(self.install_json()["engine"], str(self.release / "bin/wallarium"))

    def test_workers_and_cef_runtime_of_the_release(self):
        """Decision `packaging/worker-paths-install-property`: the manager takes its trusted helpers from install.json."""
        (self.release / "bin").mkdir(exist_ok=True)
        for name in ("wlr-shader-worker", "wlr-script-worker", "wlr-cef-helper"):
            (self.release / "bin" / name).write_bytes(b"\x7fELF")
        self.install(environ={"HOME": str(self.home)}, cef_runtime="/opt/cef158")
        record = self.install_json()
        self.assertEqual(record["workers"], {
            "shader": str(self.release / "bin/wlr-shader-worker"),
            "script": str(self.release / "bin/wlr-script-worker"),
            "cef_helper": str(self.release / "bin/wlr-cef-helper")})
        self.assertEqual(record["cef_runtime"], "/opt/cef158")
        # A later install without --cef-runtime keeps the known runtime.
        self.install(environ={"HOME": str(self.home)})
        self.assertEqual(self.install_json()["cef_runtime"], "/opt/cef158")
        with self.assertRaises(package.PackageError):
            self.install(environ={"HOME": str(self.home)}, cef_runtime="relative/cef")

    def test_invalid_launcher_and_engine_are_refused(self):
        for options in ({"launcher": "relative/x"}, {"launcher": "/a/../b"},
                        {"engine": "bin/e"}, {"engine": "/a//b"}):
            with self.subTest(options=options), self.assertRaises(package.PackageError):
                self.install(environ={"HOME": str(self.home)}, **options)

    def test_unit_file_present_gives_no_note_and_custom_unit_is_recorded(self):
        units = self.home / ".config/systemd/user"
        units.mkdir(parents=True)
        (units / "wlr-custom.service").write_text("[Service]\n")
        result, text = self.install(environ={"HOME": str(self.home)}, service_unit="wlr-custom.service")
        self.assertEqual(self.install_json()["service_unit"], "wlr-custom.service")
        self.assertNotIn("not found in", text)

    def test_no_service_records_null(self):
        result, text = self.install(service_unit=None)
        self.assertEqual(self.install_json()["service_unit"], None)
        self.assertIn("no service unit", text)

    def test_bad_unit_names_are_refused_before_any_change(self):
        before = snapshot(self.home, self.dotfiles)
        for name in ("a.timer", "-a.service", "a@.service", "a b.service", "../a.service", ".service"):
            with self.assertRaises(package.PackageError, msg=name):
                self.install(service_unit=name)
        self.assertEqual(snapshot(self.home, self.dotfiles), before)

    def test_reinstall_with_other_unit_replaces_install_json(self):
        self.install()
        result, text = self.install(service_unit="other.service")
        self.assertEqual(result["status"], "applied")
        self.assertIn("replace   " + str(self.data / package.INSTALL_FILE), text)
        self.assertEqual(self.install_json()["service_unit"], "other.service")

    def test_uninstall_removes_install_json_unless_edited(self):
        self.install()
        self.uninstall()
        self.assertFalse((self.data / package.INSTALL_FILE).exists())
        self.install()
        (self.data / package.INSTALL_FILE).write_text('{"version":1,"service_unit":"mine.service"}\n')
        result, text = self.uninstall()
        self.assertTrue((self.data / package.INSTALL_FILE).exists())
        self.assertIn("left in place (not written by gui-install or changed since): "
                      + str(self.data / package.INSTALL_FILE), text)


class EngineReleaseTests(GuiFixture):
    def write_launcher(self, release):
        launcher = self.home / ".local/bin/wallarium-session"
        launcher.parent.mkdir(parents=True, exist_ok=True)
        launcher.write_text(f"#!/bin/sh\nset -eu\nengine='{release}/bin/wallarium'\n")
        launcher.chmod(0o700)

    def test_release_other_than_the_engines_is_refused_before_any_change(self):
        installed = self.root / "releases/rel-old"
        self.write_launcher(installed)
        before = snapshot(self.home, self.dotfiles)
        with self.assertRaises(package.PackageError) as error:
            self.install(tray_control=Untouchable())
        self.assertIn(f"install the GUI from {installed}, or engine-install {self.release} first; nothing changed",
                      str(error.exception))
        self.assertEqual(snapshot(self.home, self.dotfiles), before)

    def test_release_of_the_installed_engine_is_installed(self):
        binary = self.release / "bin/wallarium"
        binary.write_bytes(b"\x7fELF fake engine")
        binary.chmod(0o755)
        self.write_launcher(self.release)
        result, text = self.install()
        self.assertEqual(result["status"], "applied", text)
        self.assertEqual(json.loads((self.data / package.INSTALL_FILE).read_text())["engine"], str(binary))

    def test_explicit_engine_must_be_the_launchers(self):
        self.write_launcher(self.release)
        with self.assertRaisesRegex(package.PackageError, r"--engine .* differs from the engine"):
            self.install(engine=str(self.release / "bin/other-engine"))


class CliTests(GuiFixture):
    def test_cli_uses_home_defaults(self):
        environment = {key: value for key, value in os.environ.items()
                       if key not in ("XDG_DATA_HOME", "XDG_CONFIG_HOME")}
        environment["HOME"] = str(self.home)
        run = subprocess.run(["/usr/bin/python3", str(TOOL), "gui-install", "--release-dir", str(self.release),
                              "--niri-autostart", "--tray-autostart", "force", "--no-tray-restart"],
                             capture_output=True, text=True, timeout=10, env=environment)
        self.assertEqual(run.returncode, 0, run.stderr)
        result = json.loads(run.stdout.splitlines()[-1])
        self.assertEqual(result["status"], "applied")
        self.assertTrue((self.data / "applications/wallarium-picker.desktop").is_file())
        self.assertIn(package.NIRI_BEGIN, self.real_config.read_text())
        self.assertEqual(json.loads((self.data / package.INSTALL_FILE).read_text())["service_unit"],
                         package.DEFAULT_SERVICE_UNIT)
        run = subprocess.run(["/usr/bin/python3", str(TOOL), "gui-install", "--release-dir", str(self.release),
                              "--no-service", "--tray-autostart", "off"],
                             capture_output=True, text=True, timeout=10, env=environment)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIsNone(json.loads((self.data / package.INSTALL_FILE).read_text())["service_unit"])
        run = subprocess.run(["/usr/bin/python3", str(TOOL), "gui-install", "--release-dir", str(self.root / "none"),
                              "--dry-run"], capture_output=True, text=True, timeout=10, env=environment)
        self.assertEqual(run.returncode, 1)
        self.assertIn("missing GUI binary", run.stderr)

    def test_the_documented_bundle_command_takes_relative_paths(self):
        release = self.root / "releases/from-source"
        release.mkdir()
        run = subprocess.run(["/usr/bin/python3", str(TOOL), "gui-bundle", "--release-dir", str(release),
                              "--target-dir", os.path.relpath(self.root / "target-rel-a", DATA.parents[2]),
                              "--data-dir", "crates/wlr-gui/data"],
                             cwd=DATA.parents[2], capture_output=True, text=True, timeout=10)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertTrue((release / "share" / package.GNOME_EXTENSION / "extension.js").is_file())

    def test_cli_auto_without_a_reachable_bus_skips_tray_autostart(self):
        # A session bus address that does not exist: the real check runs but never reaches the user's bus.
        runtime = self.root / "runtime"
        runtime.mkdir(mode=0o700)
        environment = {key: value for key, value in os.environ.items()
                       if key not in ("XDG_DATA_HOME", "XDG_CONFIG_HOME")}
        environment.update(HOME=str(self.home), XDG_RUNTIME_DIR=str(runtime),
                           DBUS_SESSION_BUS_ADDRESS="unix:path=" + str(runtime / "no-bus"))
        run = subprocess.run(["/usr/bin/python3", str(TOOL), "gui-install", "--release-dir", str(self.release),
                              "--niri-autostart", "--no-tray-restart"],
                             capture_output=True, text=True, timeout=30, env=environment)
        self.assertEqual(run.returncode, 0, run.stderr)
        result = json.loads(run.stdout.splitlines()[-1])
        self.assertEqual((result["status"], result["tray_autostart"]), ("applied", False))
        self.assertIn("tray autostart not configured", run.stdout)
        self.assertIn("--tray-autostart force overrides", run.stdout)
        self.assertEqual(self.real_config.read_bytes(), USER_CONFIG)
        run = subprocess.run(["/usr/bin/python3", str(TOOL), "gui-install", "--release-dir", str(self.release),
                              "--niri-autostart", "--tray-autostart", "off"],
                             capture_output=True, text=True, timeout=10, env=environment)
        self.assertEqual(run.returncode, 1)
        self.assertIn("contradicts --tray-autostart off", run.stderr)


class TrayHostTests(GuiFixture):
    """Tray autostart only where a StatusNotifierWatcher can show the icon (decision `gui/tray-autostart-install-flag`)."""

    @staticmethod
    def probe(present, how="busctl"):
        calls = []
        def check(environ):
            calls.append(environ)
            return present, how
        check.calls = calls
        return check

    def test_no_watcher_skips_the_niri_block_and_says_why(self):
        probe = self.probe(False)
        result, text = self.install(niri_autostart=True, sni_probe=probe)
        self.assertEqual((result["status"], result["tray_autostart"]), ("applied", False))
        self.assertEqual(len(probe.calls), 1)
        self.assertEqual(self.real_config.read_bytes(), USER_CONFIG)
        self.assertIn("no org.kde.StatusNotifierWatcher on the session bus (asked with busctl)", text)
        self.assertIn("AppIndicator and KStatusNotifierItem Support", text)
        self.assertIn("--niri-autostart: niri tray block not written", text)
        self.assertNotIn("start it now", text)
        self.assertTrue((self.data / "applications/wallarium-picker.desktop").is_file())
        self.assertIsNone(json.loads((self.data / package.GUI_STATE).read_text())["niri_config"])

    def test_unknown_bus_is_treated_as_no_watcher(self):
        result, text = self.install(niri_autostart=True, sni_probe=self.probe(None, "no session bus client"))
        self.assertFalse(result["tray_autostart"])
        self.assertIn("could not check for org.kde.StatusNotifierWatcher: no session bus client", text)
        self.assertEqual(self.real_config.read_bytes(), USER_CONFIG)

    def test_dry_run_shows_the_decision(self):
        before = snapshot(self.home, self.dotfiles)
        result, text = self.install(niri_autostart=True, dry_run=True, sni_probe=self.probe(False))
        self.assertEqual(result["status"], "dry-run")
        self.assertIn("tray autostart not configured", text)
        self.assertNotIn("spawn-at-startup", text)
        self.assertEqual(snapshot(self.home, self.dotfiles), before)
        _, text = self.install(niri_autostart=True, dry_run=True, sni_probe=self.probe(True, "gdbus"))
        self.assertIn("org.kde.StatusNotifierWatcher is on the session bus (asked with gdbus)", text)
        self.assertIn('+spawn-at-startup "', text)

    def test_force_writes_the_block_without_asking(self):
        def refuse(environ):
            raise AssertionError("force must not ask the bus")
        result, text = self.install(niri_autostart=True, tray_autostart="force", sni_probe=refuse)
        self.assertTrue(result["tray_autostart"])
        self.assertIn("tray autostart forced", text)
        self.assertIn(package.NIRI_BEGIN, self.real_config.read_text())

    def test_off_contradicts_niri_autostart_and_otherwise_skips(self):
        before = snapshot(self.home, self.dotfiles)
        with self.assertRaisesRegex(package.PackageError, "contradicts --tray-autostart off; nothing changed"):
            self.install(niri_autostart=True, tray_autostart="off")
        self.assertEqual(snapshot(self.home, self.dotfiles), before)
        result, text = self.install(tray_autostart="off", sni_probe=self.probe(True))
        self.assertFalse(result["tray_autostart"])
        self.assertIn("tray autostart off", text)
        with self.assertRaisesRegex(package.PackageError, "--tray-autostart must be one of"):
            self.install(tray_autostart="maybe")

    def test_existing_block_is_kept_and_named_when_no_watcher(self):
        self.install(niri_autostart=True)
        with_block = self.real_config.read_bytes()
        newer = self.make_release("rel-b")
        _, text = self.install(newer, niri_autostart=True, sni_probe=self.probe(False))
        self.assertEqual(self.real_config.read_bytes(), with_block)
        self.assertIn(f"the existing niri tray block ({self.release}/bin/wallarium-tray) is kept", text)
        # The block is still recorded as managed, so gui-uninstall --niri-autostart can remove it.
        self.assertEqual(json.loads((self.data / package.GUI_STATE).read_text())["niri_config"], str(self.config))


class TrayRestartTests(GuiFixture):
    """gui-install replaces the running tray (decision `gui/install-replaces-running-tray`)."""

    def old_tray(self, release, unit="wallarium-tray-20261119-211901.service", pid=777):
        return {"unit": unit, "pid": pid, "binary": f"{release}/bin/wallarium-tray"}

    def test_reinstall_stops_the_old_tray_and_starts_the_new(self):
        self.install()
        newer = self.make_release("rel-b")
        old = self.old_tray(self.release)
        tray = FakeTray(running=[old])
        result, text = self.install(newer, tray_control=tray)
        new_binary = f"{newer}/bin/wallarium-tray"
        unit = result["tray"]["unit"]
        self.assertRegex(unit, r"^wallarium-tray-\d{8}-\d{6}\.service$")
        self.assertEqual(tray.calls[0], ("running", (new_binary, f"{self.release}/bin/wallarium-tray")))
        self.assertEqual(tray.calls[1:], [("stop", old["unit"]), ("start", unit, new_binary), ("active", unit)])
        self.assertEqual(result["tray"], {"stopped": [old["unit"]], "unit": unit, "running": True, "error": None})
        self.assertIn(f"stop the running tray {old['unit']}", text)
        self.assertIn(f"tray: {unit} running", text)

    def test_a_tray_started_outside_systemd_is_stopped_by_pid(self):
        newer = self.make_release("rel-b")
        self.install()
        tray = FakeTray(running=[self.old_tray(self.release, unit=None, pid=9001)])
        result, _ = self.install(newer, tray_control=tray)
        self.assertEqual(result["tray"]["stopped"], [9001])

    def test_first_install_starts_the_tray(self):
        tray = FakeTray()
        result, _ = self.install(tray_control=tray)
        unit = result["tray"]["unit"]
        binary = f"{self.release}/bin/wallarium-tray"
        self.assertEqual(tray.calls, [("running", (binary,)), ("start", unit, binary), ("active", unit)])
        self.assertTrue(result["tray"]["running"])

    def test_the_tray_of_this_release_already_running_is_left_alone(self):
        self.install()
        tray = FakeTray(running=[self.old_tray(self.release)])
        result, text = self.install(tray_control=tray)
        self.assertEqual(tray.calls, [("running", (f"{self.release}/bin/wallarium-tray",
                                                   f"{self.release}/bin/wallarium-tray"))])
        self.assertNotIn("tray", result)
        self.assertIn("the tray of this release is already running", text)

    def test_no_watcher_or_opt_out_leaves_the_tray_alone(self):
        result, _ = self.install(sni_probe=lambda environ: (False, "busctl"), tray_control=Untouchable())
        self.assertNotIn("tray", result)
        result, text = self.install(self.make_release("rel-b"), tray_restart=False, tray_control=Untouchable())
        self.assertNotIn("tray", result)
        self.assertIn("--no-tray-restart", text)

    def test_dry_run_only_describes_the_replacement(self):
        tray = FakeTray(running=[self.old_tray("/old/release")])
        result, text = self.install(dry_run=True, tray_control=tray)
        self.assertEqual([call[0] for call in tray.calls], ["running"])
        self.assertIn("stop the running tray wallarium-tray-20261119-211901.service (/old/release/bin/wallarium-tray)",
                      text)
        self.assertIn("start the tray: systemd-run --user --unit=wallarium-tray-", text)

    def test_a_tray_that_does_not_come_up_is_reported_not_fatal(self):
        result, text = self.install(tray_control=FakeTray(active=False))
        self.assertEqual(result["status"], "applied")
        self.assertFalse(result["tray"]["running"])
        self.assertIn("exit code 3: no StatusNotifierWatcher", result["tray"]["error"])
        self.assertIn("NOT running", text)
        result, _ = self.install(self.make_release("rel-b"), tray_control=FakeTray(fail_start="no systemd-run"))
        self.assertEqual(result["tray"]["error"], "no systemd-run")


class UninstallStopsTheTray(GuiFixture):
    def test_trays_of_this_installation_are_stopped_and_others_are_not(self):
        self.install()
        other = self.make_release("rel-older")
        rows = [{"unit": "wallarium-tray-1.service", "pid": 1, "binary": f"{self.release}/bin/wallarium-tray"},
                {"unit": None, "pid": 2, "binary": f"{other}/bin/wallarium-tray"},
                {"unit": "wallarium-tray-3.service", "pid": 3, "binary": "/usr/lib/wallarium/bin/wallarium-tray"}]
        tray = FakeTray(running=rows)
        _, text = self.uninstall(dry_run=True, tray_control=tray)
        self.assertEqual(tray.calls, [])
        _, text = self.uninstall(tray_control=tray)
        self.assertEqual([call for call in tray.calls if call[0] == "stop"],
                         [("stop", "wallarium-tray-1.service"), ("stop", 2)])
        self.assertIn("stopped the tray wallarium-tray-1.service\nstopped the tray PID 2\n", text)

    def test_trays_are_found_when_the_home_directory_is_a_link(self):
        real = self.root / "real-home"
        binary = real / "releases/r/bin/wallarium-tray"
        binary.parent.mkdir(parents=True)
        binary.write_bytes(Path("/bin/sleep").resolve().read_bytes())
        binary.chmod(0o755)
        (self.root / "link").symlink_to(real)
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "systemctl").write_text("#!/bin/sh\n")
        (tools / "systemctl").chmod(0o755)
        child = subprocess.Popen([str(binary), "30"])
        self.addCleanup(child.wait)
        self.addCleanup(lambda: child.poll() is None and child.kill())
        with patch.object(package, "SYSTEM_BIN", (str(tools),)):
            notes = package.stop_trays(package.TrayControl({}), str(self.root / "link/releases"))
        self.assertEqual(notes, [f"stopped the tray PID {child.pid}"])
        self.assertEqual(child.wait(timeout=5), -15)

    def test_no_tray_is_reported_as_stopped_when_none_runs(self):
        self.install()
        _, text = self.uninstall()
        self.assertNotIn("tray of this installation", text)
        self.assertNotIn("stopped the tray", text)

    def test_a_tray_that_does_not_stop_does_not_stop_the_uninstall(self):
        self.install()
        tray = FakeTray(running=[{"unit": None, "pid": 2, "binary": f"{self.release}/bin/wallarium-tray"}])

        def refuse(row):
            raise package.PackageError("tray PID 2 did not exit")
        tray.stop = refuse
        _, text = self.uninstall(tray_control=tray)
        self.assertIn("the tray was not stopped (tray PID 2 did not exit)", text)
        self.assertFalse((self.data / "applications/wallarium-picker.desktop").exists())


class TrayControlTests(unittest.TestCase):
    """The real TrayControl against fake systemctl/systemd-run and a child process of this test."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="tray-control-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.log = self.root / "log"
        original = package.SYSTEM_BIN
        package.SYSTEM_BIN = (str(self.bin),)
        self.addCleanup(setattr, package, "SYSTEM_BIN", original)

    def client(self, name, script):
        path = self.bin / name
        path.write_text(f'#!/bin/sh\necho "{name} $*" >> "{self.log}"\n{script}\n')
        path.chmod(0o755)

    def test_units_are_listed_with_their_binary_and_stopped_by_unit(self):
        child = subprocess.Popen(["/bin/sleep", "30"])
        self.addCleanup(child.wait)
        self.addCleanup(child.kill)
        self.client("systemctl", 'case "$2" in list-units) echo "wallarium-tray-1.service loaded active running x";'
                    ' echo "not-a-tray.service loaded active running y";; show) echo ' + str(child.pid) + ';; esac')
        control = package.TrayControl({})
        trays = control.running(["/nonexistent/bin/wallarium-tray"])
        self.assertEqual(trays, [{"unit": "wallarium-tray-1.service", "pid": child.pid,
                                  "binary": os.readlink(f"/proc/{child.pid}/exe")}])
        control.stop(trays[0])
        self.assertIn("systemctl --user stop wallarium-tray-1.service", self.log.read_text())
        self.client("systemd-run", "exit 0")
        control.start("wallarium-tray-2.service", "/r/bin/wallarium-tray")
        self.assertIn("systemd-run --user --unit=wallarium-tray-2.service --collect --quiet /r/bin/wallarium-tray",
                      self.log.read_text())

    def test_a_plain_tray_process_is_found_by_exact_binary_and_stopped_by_pid(self):
        self.client("systemctl", "exit 0")
        release = self.root / "release/bin"
        release.mkdir(parents=True)
        binary = release / "wallarium-tray"
        binary.write_bytes(Path("/bin/sleep").resolve().read_bytes())
        binary.chmod(0o755)
        child = subprocess.Popen([str(binary), "30"])
        self.addCleanup(child.wait)
        self.addCleanup(lambda: child.poll() is None and child.kill())
        control = package.TrayControl({})
        trays = control.running([str(binary)])
        self.assertEqual(trays, [{"unit": None, "pid": child.pid, "binary": str(binary)}])
        control.stop(trays[0])
        self.assertEqual(child.wait(timeout=5), -15)

    def test_a_failing_start_is_an_error(self):
        self.client("systemd-run", "echo 'Failed to connect to bus' >&2; exit 1")
        with self.assertRaisesRegex(package.PackageError, "Failed to connect to bus"):
            package.TrayControl({}).start("wallarium-tray-3.service", "/r/bin/wallarium-tray")


class SniProbeTests(unittest.TestCase):
    """sni_watcher_present against fake clients in a fake system directory (never the real bus)."""

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="sni-probe-")
        self.addCleanup(temp.cleanup)
        self.bin = Path(temp.name)
        original = package.SYSTEM_BIN
        package.SYSTEM_BIN = (str(self.bin),)
        self.addCleanup(setattr, package, "SYSTEM_BIN", original)

    def client(self, name, stdout="", code=0, stderr=""):
        path = self.bin / name
        path.write_text(f"#!/bin/sh\nprintf '%s' '{stdout}'\nprintf '%s\\n' '{stderr}' >&2\nexit {code}\n")
        path.chmod(0o755)

    def test_answers_of_each_client_are_understood(self):
        for name, stdout, expected in (("busctl", "b true\n", True), ("busctl", "b false\n", False),
                                       ("gdbus", "(true,)\n", True), ("gdbus", "(false,)\n", False),
                                       ("dbus-send", "method return time=1 sender=x\n   boolean false\n", False),
                                       ("dbus-send", "method return\n   boolean true\n", True)):
            for old in self.bin.iterdir():
                old.unlink()
            self.client(name, stdout)
            self.assertEqual(package.sni_watcher_present({}), (expected, name), (name, stdout))

    def test_a_failing_client_falls_through_to_the_next(self):
        self.client("busctl", code=1, stderr="Failed to connect to user scope bus")
        self.client("gdbus", "(false,)\n")
        self.assertEqual(package.sni_watcher_present({}), (False, "gdbus"))

    def test_no_answer_is_unknown_with_reasons(self):
        present, why = package.sni_watcher_present({})
        self.assertIsNone(present)
        self.assertIn("no session bus client", why)
        self.client("busctl", code=1, stderr="Failed to connect to user scope bus")
        self.client("dbus-send", "garbage\n")
        present, why = package.sni_watcher_present({})
        self.assertIsNone(present)
        self.assertIn("busctl: Failed to connect to user scope bus", why)
        self.assertIn("dbus-send: ", why)


if __name__ == "__main__":
    unittest.main()
