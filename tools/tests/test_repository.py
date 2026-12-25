"""packaging/repository: what publish.sh accepts and in which order it publishes, and install.sh.

Signatures and real package managers are checked in containers by packaging/repository/check/run.sh.
"""
import hashlib
import importlib.util
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest

REPO = pathlib.Path(__file__).resolve().parents[2]
FOLDER = REPO / "packaging/repository"
PAGES = "https://wallarium.github.io/wallarium/"

spec = importlib.util.spec_from_file_location("build_site", FOLDER / "build_site.py")
build_site = importlib.util.module_from_spec(spec)
spec.loader.exec_module(build_site)

# Keeps the releases in $FAKE/releases.json as {tag: {file: digest}} and the calls in $FAKE/calls.
GH = r"""
import hashlib, json, os, pathlib, sys
fake, arguments = pathlib.Path(os.environ["FAKE"]), sys.argv[1:]
store = fake / "releases.json"
releases = json.loads(store.read_text())
if arguments[0] == "api" and arguments[-1].endswith("/pages"):
    sys.exit(0 if (fake / "pages").exists() else "HTTP 404")
if arguments[:3] == ["api", "-X", "POST"]:
    sys.exit((fake / "pages").touch())
if arguments[0] == "api":
    release = releases.get(arguments[2].rsplit("/", 1)[1])
    if release is None:
        sys.exit("HTTP 404")
    for name, digest in release.items():
        print(name, "uploaded" if digest else "starter", f"sha256:{digest}" if digest else "null")
    sys.exit()
verb, tag = arguments[1], arguments[2]
if verb == "view":
    sys.exit(tag not in releases)
with open(fake / "calls", "a") as calls:
    flags = [a for a in arguments if a in ("--prerelease", "--latest=false")]
    calls.write(" ".join([verb, *(flags if verb == "create" else [os.path.basename(arguments[3])])]) + "\n")
if verb == "create":
    releases[tag] = {}
elif verb == "upload":
    path = pathlib.Path(arguments[3])
    if releases[tag].get(path.name, "") is not None and path.name in releases[tag]:
        sys.exit("asset exists")
    releases[tag][path.name] = hashlib.sha256(path.read_bytes()).hexdigest()
elif verb == "delete-asset":
    del releases[tag][arguments[3]]
store.write_text(json.dumps(releases))
"""
# The site is what the gh-pages branch of the remote has.
CURL = r"""
import os, subprocess, sys
url, pages = sys.argv[-1], os.environ["PAGES"]
if url.startswith(pages):
    done = subprocess.run(["git", "-C", os.environ["REMOTE"], "show", "gh-pages:" + url[len(pages):]],
                          capture_output=True)
    open(sys.argv[sys.argv.index("-o") + 1], "wb").write(done.stdout)
    sys.exit(22 if done.returncode else 0)
"""


def digest(data):
    return hashlib.sha256(data).hexdigest()


class Temporary(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.dir = pathlib.Path(folder.name)
        self.bin = self.dir / "bin"
        self.bin.mkdir()

    def program(self, name, text):
        path = self.bin / name
        path.write_text(text)
        path.chmod(0o755)


class ReadFiles(Temporary):
    NAMES = ["wallarium-1.2.0-x86_64-linux.tar.zst"] + [
        name.format(*package) for package in (("wallarium", "1.2.0"), ("wallarium-web", "1.2.0"),
                                              ("wallarium-cef158", "158.0.7"))
        for name in ("{}_{}-1_amd64.deb", "{}-{}-1.x86_64.rpm", "{}-{}-1-x86_64.pkg.tar.zst")]

    def files(self, names):
        folder = self.dir / "files"
        folder.mkdir()
        for name in names:
            (folder / name).write_text(name)
            (folder / f"{name}.sha256").write_text(f"{digest(name.encode())}  {name}\n")
        return folder

    def refused(self, folder, message):
        with self.assertRaisesRegex(build_site.Refused, message):
            build_site.read_files(folder)

    def test_complete_set(self):
        families, archive, version = build_site.read_files(self.files(self.NAMES))
        self.assertEqual((archive.name, version), (self.NAMES[0], ("1.2.0", 1)))
        self.assertEqual({family: set(files) for family, files in families.items()},
                         dict.fromkeys(("deb", "rpm", "pacman"), {"wallarium", "wallarium-web", "wallarium-cef158"}))

    def test_changed_file(self):
        folder = self.files(self.NAMES)
        (folder / self.NAMES[1]).write_text("other")
        self.refused(folder, "does not match")

    def test_missing_package_of_one_family(self):
        self.refused(self.files(self.NAMES[:-1]), "families differ")

    def test_archive_of_another_version(self):
        self.refused(self.files(["wallarium-1.1.0-x86_64-linux.tar.zst", *self.NAMES[1:]]), "is not version 1.2.0")

    def test_older_version_than_published(self):
        state = {"version": "1.10.0", "release": 1}
        for version in (("1.10.0", 1), ("1.10.0", 2), ("1.11.0", 1)):
            build_site.check_successor(state, version)
        for version in (("1.9.0", 5), ("1.10.0", 0)):
            with self.assertRaisesRegex(build_site.Refused, "older than the published"):
                build_site.check_successor(state, version)


class RepositoryVersion(unittest.TestCase):
    def test_lower_version_than_published(self):
        state = {"packages": {name: {"name": "wallarium-repository"} for name in (
            "wallarium-repository_10-1_amd64.deb", "wallarium-repository-10-1.x86_64.rpm")}}
        for version in ("10", "11"):
            build_site.check_repository_version({"REPOSITORY_VERSION": version}, state)
        build_site.check_repository_version({"REPOSITORY_VERSION": "1"}, {})
        with self.assertRaisesRegex(build_site.Refused, "lower than the published 10"):
            build_site.check_repository_version({"REPOSITORY_VERSION": "9"}, state)


class Push(Temporary):
    def setUp(self):
        super().setUp()
        self.program("gh", f"#!{sys.executable}\n{GH}")
        self.program("curl", f"#!{sys.executable}\n{CURL}")
        self.program("sleep", "#!/bin/sh\nexit 0\n")
        self.remote, self.out = self.dir / "remote.git", self.dir / "out"
        self.env = {**os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}", "FAKE": str(self.dir), "PAGES": PAGES,
                    "REMOTE": str(self.remote), "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_COUNT": "2",
                    "GIT_CONFIG_KEY_0": "user.name", "GIT_CONFIG_VALUE_0": "Test",
                    "GIT_CONFIG_KEY_1": "user.email", "GIT_CONFIG_VALUE_1": "test@localhost"}
        self.git("init", "-q", "--bare", self.remote)
        self.releases({"v1.0.0": {"archive": digest(b"archive")}})

    def git(self, *arguments):
        return subprocess.run(["git", *map(str, arguments)], env=self.env, check=True, capture_output=True,
                              text=True).stdout

    def releases(self, value=None):
        store = self.dir / "releases.json"
        if value is not None:
            store.write_text(json.dumps(value))
        return json.loads(store.read_text())

    def prepare(self, packages, previous=()):
        """What `publish.sh prepare` leaves behind."""
        subprocess.run(["rm", "-rf", self.out], check=True)
        site, folder = self.out / "site", self.out / "packages"
        folder.mkdir(parents=True)
        for name in ("install.sh", "apt/mirrors.txt", "apt/dists/stable/InRelease", "rpm/mirrorlist",
                     "rpm/7/repodata/repomd.xml", "rpm/7/repodata/repomd.xml.asc", "pacman/x86_64/wallarium.db",
                     "pacman/x86_64/wallarium.db.sig"):
            path = site / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"{name} {packages}")
        for name in packages:
            (folder / name).write_text(name)
        rows = {name: {"sha256": digest(name.encode())} for name in packages}
        (site / "published.json").write_text(json.dumps({
            "version": "1.0.0", "time": 7, "archive": {"name": "archive", "sha256": digest(b"archive")},
            "packages": rows, "previous": {name: {"sha256": digest(name.encode())} for name in previous}}))
        if self.git("-C", self.remote, "branch", "--list", "gh-pages"):
            self.git("clone", "-q", "-b", "gh-pages", self.remote, self.out / "current")
            base = self.git("-C", self.out / "current", "rev-parse", "HEAD")
        else:
            self.git("init", "-q", "-b", "gh-pages", self.out / "current")
            self.git("-C", self.out / "current", "remote", "add", "origin", self.remote)
            base = ""
        (self.out / "base").write_text(base)

    def push(self):
        return subprocess.run(["sh", str(FOLDER / "publish.sh"), "push", "--out", str(self.out)], env=self.env,
                              capture_output=True, text=True, timeout=60, check=False)

    def published(self, name="install.sh"):
        return subprocess.run(["git", "-C", self.remote, "show", f"gh-pages:{name}"], capture_output=True, text=True,
                              check=False).stdout

    def calls(self):
        path = self.dir / "calls"
        text = path.read_text().splitlines() if path.exists() else []
        path.unlink(missing_ok=True)
        return text

    def test_files_before_the_site_and_old_files_after_the_next_but_one(self):
        self.prepare(["a", "runtime"])
        done = self.push()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        # Never "latest": the link to the latest release belongs to the program.
        self.assertEqual(self.calls(), ["create --prerelease --latest=false", "upload a", "upload runtime"])
        self.assertIn("'a'", self.published())

        self.prepare(["b", "runtime"], previous=["a", "runtime"])
        self.assertEqual(self.push().returncode, 0)
        self.assertEqual(self.calls(), ["upload b"])
        self.prepare(["c", "runtime"], previous=["b", "runtime"])
        self.assertEqual(self.push().returncode, 0)
        self.assertEqual(self.calls(), ["upload c", "delete-asset a"])
        self.assertEqual(self.push().returncode, 0, "a repeated push has nothing to do")
        self.assertEqual(self.calls(), [])

    def test_a_published_file_is_never_replaced(self):
        self.prepare(["a"])
        self.assertEqual(self.push().returncode, 0)
        site = self.published()
        self.calls()
        self.releases({**self.releases(), "packages": {"a": digest(b"other")}})
        self.prepare(["a", "b"], previous=["a"])
        done = self.push()
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("never replaced", done.stderr)
        self.assertEqual((self.calls(), self.published()), ([], site))

    def test_a_release_leaves_the_project_page(self):
        self.prepare(["a"])
        self.assertEqual(self.push().returncode, 0)
        current, page = self.out / "current", ("index.html", "ru/index.html", "page/style.css")
        for name in (*page, "old/list"):
            (current / name).parent.mkdir(exist_ok=True)
            (current / name).write_text(name)
        self.git("-C", current, "add", "-A")
        self.git("-C", current, "commit", "-q", "-m", "page")
        self.git("-C", current, "push", "-q", "origin", "HEAD:gh-pages")
        self.prepare(["b"], previous=["a"])
        done = self.push()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("'b'", self.published())
        self.assertEqual([self.published(name) for name in page], list(page))
        self.assertEqual(self.published("old/list"), "", "what no release has any more goes away")

    def reject_pushes(self, reject):
        hook = self.remote / "hooks/pre-receive"
        hook.parent.mkdir(exist_ok=True)
        hook.write_text(f"#!/bin/sh\nexit {int(reject)}\n")
        hook.chmod(0o755)

    def test_push_again_after_git_refused(self):
        for packages, previous in ((["a"], []), (["b"], ["a"])):
            with self.subTest(packages):
                self.prepare(packages, previous)
                self.reject_pushes(True)
                self.assertNotEqual(self.push().returncode, 0)
                self.assertNotIn(f"'{packages[0]}'", self.published())
                self.reject_pushes(False)
                self.calls()
                done = self.push()
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertEqual(self.calls(), [], "the files are there already")
                self.assertIn(f"'{packages[0]}'", self.published())

    def test_prepare_again_after_git_refused(self):
        """A new signature makes another file of the same name, and no published list names the first one."""
        self.reject_pushes(True)
        self.prepare(["a"])
        self.assertNotEqual(self.push().returncode, 0)
        self.reject_pushes(False)
        self.releases({**self.releases(), "packages": {"a": digest(b"first signature")}})
        self.calls()
        self.prepare(["a"])
        done = self.push()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.calls(), ["delete-asset a", "upload a"])

    def test_broken_upload_is_made_again(self):
        self.releases({**self.releases(), "packages": {"a": None}})
        self.prepare(["a"])
        self.assertEqual(self.push().returncode, 0)
        self.assertEqual(self.calls(), ["delete-asset a", "upload a"])

    def test_the_release_comes_first(self):
        self.releases({"v1.0.0": {"archive": digest(b"another build")}})
        self.prepare(["a"])
        done = self.push()
        self.assertIn("publish the release first", done.stderr)
        self.assertEqual((done.returncode, self.calls(), self.published()), (1, [], ""))

    def test_site_changed_since_prepare(self):
        self.prepare(["a"])
        self.assertEqual(self.push().returncode, 0)
        self.prepare(["b"], previous=["a"])
        self.git("-C", self.out / "current", "commit", "-q", "--allow-empty", "-m", "other")
        self.git("-C", self.out / "current", "push", "-q", "origin", "HEAD:gh-pages")
        self.git("-C", self.out / "current", "reset", "-q", "--hard", "HEAD^")
        self.calls()
        done = self.push()
        self.assertIn("run it again", done.stderr)
        self.assertEqual((done.returncode, self.calls()), (1, []))


class Prepare(Temporary):
    """publish.sh in a copy of the tree, with a podman that only writes down how it was called."""

    def setUp(self):
        super().setUp()
        self.tree = self.dir / "tree"
        for name in ("packaging/repository/publish.sh", "packaging/repository/repository.conf",
                     "packaging/linux/build/Containerfile", "README.md", "README.ru.md"):
            (self.tree / name).parent.mkdir(parents=True, exist_ok=True)
            (self.tree / name).write_bytes((REPO / name).read_bytes())
        self.program("podman", f'#!/bin/sh\nprintf "%s\\n" "$@" >{self.dir}/podman.$1\n')
        self.home, self.files = self.dir / "gnupg", self.dir / "files"
        self.home.mkdir(mode=0o700)
        self.files.mkdir()
        gpg = ["gpg", "--homedir", str(self.home), "--batch", "--quiet"]
        subprocess.run([*gpg, "--passphrase", "", "--quick-generate-key", "test", "ed25519", "sign", "never"],
                       check=True, capture_output=True)
        self.addCleanup(subprocess.run, ["gpgconf", "--homedir", str(self.home), "--kill", "all"], check=False)
        key = subprocess.run([*gpg, "--armor", "--export"], check=True, capture_output=True).stdout
        (self.tree / "packaging/repository/wallarium.asc").write_bytes(key)
        listing = subprocess.run([*gpg, "--with-colons", "--list-keys"], check=True, capture_output=True, text=True)
        self.fingerprint = next(row.split(":")[9] for row in listing.stdout.splitlines() if row.startswith("fpr"))
        subprocess.run(["git", "init", "-q", "--bare", str(self.dir / "remote.git")], check=True)

    def publish(self, *arguments):
        return subprocess.run(["sh", str(self.tree / "packaging/repository/publish.sh"), *map(str, arguments)],
                              env={**os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}"}, capture_output=True,
                              text=True, timeout=60, check=False)

    def prepare(self):
        return self.publish("prepare", "--files", self.files, "--gnupg-home", self.home, "--out", self.dir / "out",
                            "--remote", self.dir / "remote.git")

    def test_both_readme_files_name_the_key(self):
        done = self.prepare()
        self.assertIn("publish.sh fingerprint", done.stderr)
        self.assertEqual((done.returncode, (self.dir / "podman.run").exists()), (1, False))
        for _ in range(2):
            self.assertEqual(self.publish("fingerprint").stdout.strip(), self.fingerprint)
        for name in ("README.md", "README.ru.md"):
            self.assertEqual((self.tree / name).read_text().count(f"`{self.fingerprint}`"), 1, name)
        done = self.prepare()
        self.assertEqual(done.returncode, 0, done.stderr)

    def test_the_private_key_is_copied_into_memory_only(self):
        self.publish("fingerprint")
        done = self.prepare()
        self.assertEqual(done.returncode, 0, done.stderr)
        arguments = (self.dir / "podman.run").read_text().splitlines()
        keyring = arguments[arguments.index("--keyring") + 1]
        self.assertIn(keyring, [value.partition(":")[0] for option, value in zip(arguments, arguments[1:])
                                if option == "--tmpfs"])
        self.assertIn(f"{self.home}:/gnupg:ro", arguments)

        inside = self.dir / "keyring"
        inside.mkdir()
        signer = build_site.Signer(inside, self.home, self.tree / "packaging/repository/wallarium.asc", None)
        signer.close()
        self.assertEqual((signer.fingerprint, signer.home.parent), (self.fingerprint, inside))
        self.assertTrue(list(signer.home.glob("private-keys-v1.d/*.key")))


class Addresses(unittest.TestCase):
    def test_only_repository_conf_has_them(self):
        """Another hosting changes this file and the "push" of publish.sh."""
        config = build_site.read_config(FOLDER / "repository.conf")
        self.assertTrue(config["APT_URI"].endswith(config["SITE_URL"] + "/apt/mirrors.txt"))
        found = [str(path.relative_to(REPO)) for path in (REPO / "packaging").rglob("*")
                 if path.is_file() and path.suffix != ".md" and "check" not in path.parts and "macos" not in path.parts
                 and re.search(rf"{re.escape(config['SITE_URL'])}|{re.escape(config['PACKAGES_URL'])}",
                               path.read_text(errors="replace"))]
        self.assertEqual(found, ["packaging/repository/repository.conf"])

    def test_the_guides_name_the_address(self):
        site = build_site.read_config(FOLDER / "repository.conf")["SITE_URL"]
        for name in ("README.md", "README.ru.md", "docs/user/install.md", "docs/user/ru/install.md"):
            self.assertIn(f"curl -fsSL {site}/install.sh | sh", (REPO / name).read_text(), name)


class InstallScript(Temporary):
    def setUp(self):
        super().setUp()
        text = (FOLDER / "install.sh.in").read_text()
        config = build_site.read_config(FOLDER / "repository.conf")
        self.text = re.sub(r"@([A-Z0-9_]+)@", lambda found: config.get(found[1]) or
                           ("1.0.0" if found[1] == "VERSION" else found[1]), text)
        self.home = self.dir / "home"
        self.home.mkdir()
        # Whatever would change the system or use the network only leaves a mark.
        for name in ("sudo", "doas", "curl", "wget", "systemctl", "apt-get", "dnf", "pacman", "pacman-key"):
            self.program(name, f'#!/bin/sh\necho "{name} $*" >>{self.dir}/marks\nexit 1\n')
        self.program("id", "#!/bin/sh\necho 1000\n")

    def script(self, text, *arguments):
        return subprocess.run(["setsid", "sh", "-s", "--", *arguments], input=text, text=True, capture_output=True,
                              env={"PATH": f"{self.bin}:/usr/bin:/bin", "HOME": str(self.home)}, timeout=60,
                              check=False)

    def marks(self):
        path = self.dir / "marks"
        lines = path.read_text().splitlines() if path.exists() else []
        return [line for line in lines if line != "pacman --config /dev/null -Qq"]

    def end_of(self, call, **variables):
        """What the function calls `call` print in place of the whole script."""
        values = {"fresh": 0, "copy": 0, "web": 0, "where": "packages", "family": "apt", "reason": "", "have_web": ""}
        head = "".join(f"{name}='{value}'\n" for name, value in (values | variables).items())
        done = self.script(self.text.replace('main "$@"\n', head + call + "\n"))
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout

    def test_what_an_old_version_chose_has_to_be_chosen_again(self):
        """Over the packages and over a copy in the home directory of 0.1.0, which had no settings file."""
        again, stay = "choose your wallpapers and settings again", "chosen wallpapers stay"
        intent = self.home / ".local/state/wallarium/intent.json"
        intent.parent.mkdir(parents=True)
        settings = self.home / ".config/wallarium/config.toml"
        for text, has_settings in (("{}", False), ('{"project": "/w"}', False), ('{"project": "/w"}', True)):
            intent.write_text(text)
            if has_settings:
                settings.parent.mkdir(parents=True)
                settings.touch()
            lost = "project" in text and not has_settings
            for fresh in (0, 1):
                end = " ".join(self.end_of("finish_packages", fresh=fresh).split())
                self.assertEqual(again in end.lower(), lost, end)
                self.assertEqual("Choose wallpapers in Wallarium" in end, fresh == 1 and not lost, end)
            plan = " ".join(self.end_of("show_plan", copy=1).split())
            self.assertEqual(again in plan, lost, plan)
            self.assertEqual(stay in plan, not lost, plan)

    def test_a_running_service_is_not_to_be_started(self):
        start = "Start the wallpaper service"
        self.assertIn(start, self.end_of("finish_packages", was_running=1))
        self.assertNotIn(start, self.end_of("start_service() { :; }; finish_packages", was_running=1))
        self.assertNotIn(start, self.end_of("finish_packages"), "an update restarts it by itself")

    def test_a_part_of_the_script_does_nothing(self):
        end = len(self.text.rstrip()) - 1
        self.assertEqual(self.text[end], "}")
        begin = self.text.index("\n{\n") + 2
        for length in (*range(begin, end, 997), end - 1, end):
            done = self.script(self.text[:length], "--yes")
            self.assertEqual((done.stdout, self.marks(), list(self.home.iterdir())), ("", [], []), length)
            self.assertNotEqual(done.returncode, 0, length)

    def test_dry_run_changes_nothing(self):
        done = self.script(self.text, "--dry-run", "--home")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("into your home directory, with web wallpapers", done.stdout)
        self.assertEqual((self.marks(), list(self.home.iterdir())), ([], []))

    def test_archive_with_another_sum_is_not_unpacked(self):
        self.program("curl", '#!/bin/sh\nwhile [ "$1" != -o ]; do shift; done\necho other >"$2"\n')
        done = self.script(self.text, "--home")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("it was not used", done.stderr)
        self.assertEqual([str(path) for path in self.home.rglob("*") if path.is_file()], [])

    def test_unknown_option(self):
        done = self.script(self.text, "--hom")
        self.assertIn("unknown option: --hom", done.stderr)
        self.assertEqual((done.returncode, self.marks()), (1, []))


if __name__ == "__main__":
    unittest.main()
