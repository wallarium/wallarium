"""Turns finished packages into the signed apt, dnf and pacman repositories and the install script.

publish.sh runs it in the packaging container, without network:

    build_site.py --files DIR --current DIR --published DIR --config FILE --key FILE --gnupg-home DIR
                  [--passphrase-file FILE] --keyring DIR --time SECONDS --site DIR --packages DIR

--current is the site as it is now (empty before the first publication) and --published the package files
it names. --config is repository.conf with the addresses. --key has the public keys: the first one signs, and
those after it are trusted too, while a new key takes over from an old one.
--site gets the complete new site, for GitHub Pages; --packages every package file the new metadata names,
 for the "packages" release. --keyring is an empty directory in memory for the copy of the
private key. Nothing is written elsewhere.

How the files stay consistent while GitHub's caches still serve some old ones:
  apt     InRelease holds its own signature, and the lists it names are fetched by hash; the lists of the
          previous publication stay.
  dnf     one small file, rpm/mirrorlist, names a directory that never changes; the previous one stays.
  pacman  a database and its signature are two files. Between them pacman refuses the database and
          works again a moment later; it never takes an unsigned one.
  packages  a published file is never replaced: other contents need another release number.
"""
import argparse
import base64
import gzip
import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import xml.etree.ElementTree

NAMES = {
    "deb": re.compile(r"(?P<name>[a-z0-9-]+)_(?P<version>[0-9.]+)-(?P<release>[0-9]+)_amd64\.deb"),
    "rpm": re.compile(r"(?P<name>[a-z0-9-]+)-(?P<version>[0-9.]+)-(?P<release>[0-9]+)\.x86_64\.rpm"),
    "pacman": re.compile(r"(?P<name>[a-z0-9-]+)-(?P<version>[0-9.]+)-(?P<release>[0-9]+)-x86_64\.pkg\.tar\.zst"),
}
ARCHIVE = re.compile(r"wallarium-(?P<version>[0-9.]+)-x86_64-linux\.tar\.zst")
STATE = "published.json"
REPOSITORY = "wallarium-repository"
SUFFIX = {"deb": "deb", "rpm": "rpm", "pacman": "pkg.tar.zst"}
HERE = pathlib.Path(__file__).resolve().parent


class Refused(Exception):
    """The publication cannot be made from these files."""


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def run(*command, **options):
    done = subprocess.run([str(part) for part in command], capture_output=True, check=False, **options)
    if done.returncode:
        raise Refused(f"{command[0]} failed: {done.stderr.decode(errors='replace').strip()}")
    return done.stdout


def read_config(path):
    """The values of repository.conf, as sh sees them."""
    names = re.findall(r"^([A-Z_]+)=", pathlib.Path(path).read_text(), re.MULTILINE)
    script = '. "$1"; shift; for name in "$@"; do eval "printf \'%s\\n\' \\"\\$$name\\""; done'
    values = run("sh", "-euc", script, "sh", pathlib.Path(path).resolve(), *names).decode().splitlines()
    return dict(zip(names, values, strict=True))


# --------------------------------------------------------------------------- what is published

def read_files(folder):
    """{family: {package: file}}, the archive and the version, after checking every .sha256 file."""
    families = {family: {} for family in NAMES}
    archives, versions = [], {family: {} for family in NAMES}
    for path in sorted(pathlib.Path(folder).iterdir()):
        if path.suffix == ".sha256":
            continue
        family, match = next(((family, match) for family, pattern in NAMES.items()
                              if (match := pattern.fullmatch(path.name))), (None, None))
        if family is None and not ARCHIVE.fullmatch(path.name):
            continue
        recorded = path.with_name(path.name + ".sha256")
        if not recorded.is_file():
            raise Refused(f"{recorded.name} is missing")
        if recorded.read_text().split() != [sha256(path), path.name]:
            raise Refused(f"{path.name} does not match {recorded.name}")
        if family is None:
            archives.append(path)
        elif match["name"] in families[family]:
            raise Refused(f"two files of {match['name']} for {family}: leave one of them")
        else:
            families[family][match["name"]] = path
            versions[family][match["name"]] = (match["version"], int(match["release"]))
    if len(archives) != 1:
        raise Refused(f"expected one release archive, found {len(archives)}")
    if not versions["deb"] == versions["rpm"] == versions["pacman"]:
        raise Refused(f"the families differ: {versions}")
    names = set(versions["deb"])
    runtimes = [name for name in names if re.fullmatch(r"wallarium-cef[0-9]+", name)]
    if len(runtimes) != 1 or names != {"wallarium", "wallarium-web", *runtimes}:
        raise Refused(f"expected wallarium, wallarium-web and one wallarium-cefNNN, found {sorted(names)}")
    version = versions["deb"]["wallarium"]
    if versions["deb"]["wallarium-web"] != version:
        raise Refused("wallarium and wallarium-web have different versions")
    if ARCHIVE.fullmatch(archives[0].name)["version"] != version[0]:
        raise Refused(f"{archives[0].name} is not version {version[0]}")
    return families, archives[0], version


def order(version):
    return [int(part) for part in version[0].split(".")], version[1]


def check_successor(state, version):
    before = (state["version"], state["release"]) if state else version
    if order(version) < order(before):
        raise Refused("{}-{} is older than the published {}-{}: systems do not go back; "
                      "publish the old version under a new number".format(*version, *before))


# --------------------------------------------------------------------------- signing

class Signer:
    """The private key in a temporary keyring, and a second one that has only the public key."""

    def __init__(self, keyring, gnupg_home, key, passphrase_file):
        self.home, self.public = keyring / "private", keyring / "public"
        shutil.copytree(gnupg_home, self.home, ignore=lambda folder, names: [
            name for name in names if name.startswith(("S.", ".#")) or name.endswith(".lock")])
        self.public.mkdir()
        for folder in (self.home, self.public):
            folder.chmod(0o700)
        listing = run("gpg", "--homedir", self.public, "--batch", "--with-colons", "--show-keys", key).decode()
        rows = [row.split(":") for row in listing.splitlines()]
        self.trusted = [following[9] for row, following in zip(rows, rows[1:]) if row[0] == "pub"]
        if not self.trusted or any(row[0] == "sec" for row in rows):
            raise Refused(f"{key} has no public key, or a private one")
        self.fingerprint = self.trusted[0]
        run("gpg", "--homedir", self.public, "--batch", "--import", key)
        if subprocess.run(["gpg", "--homedir", self.home, "--batch", "--list-secret-keys", self.fingerprint],
                          capture_output=True, check=False).returncode:
            raise Refused(f"the private key of {self.fingerprint} is not in the given GnuPG home")
        self.options = ["--batch", "--yes"]
        if passphrase_file:
            self.options += ["--pinentry-mode", "loopback", "--passphrase-file", str(passphrase_file)]

    def sign(self, path, signature, *mode):
        run("gpg", "--homedir", self.home, *self.options, "--digest-algo", "SHA256", "--local-user", self.fingerprint,
            "--output", signature, *mode, path)

    def sign_rpm(self, path):
        macros = {"__gpg": "/usr/bin/gpg", "_gpg_name": self.fingerprint, "_gpg_path": self.home,
                  "_gpg_digest_algo": "sha256", "_gpg_sign_cmd_extra_args": " ".join(self.options)}
        run("rpmsign", *(part for name, value in macros.items() for part in ("--define", f"{name} {value}")),
            "--addsign", path)

    def verify(self, *arguments):
        """gpg --verify that accepts only this key."""
        status = run("gpg", "--homedir", self.public, "--batch", "--trust-model", "always", "--status-fd", "1",
                     "--verify", *arguments).decode()
        if not re.search(rf"^\[GNUPG:\] VALIDSIG {self.fingerprint} ", status, re.MULTILINE):
            raise Refused(f"{arguments[0]} is not signed by {self.fingerprint}")

    def rpm_key(self, path, work):
        """The trusted key that signed the rpm."""
        for number, key in enumerate(self.trusted):
            database = work / f"rpmdb-{number}"
            if not database.exists():
                database.mkdir()
                run("gpg", "--homedir", self.public, "--batch", "--armor", "--output", f"{database}.asc",
                    "--export", key)
                run("rpmkeys", "--dbpath", database, "--import", f"{database}.asc")
            done = subprocess.run(["rpmkeys", "--dbpath", database, "--define", "_pkgverify_level signature",
                                   "--checksig", path], capture_output=True, check=False)
            if done.returncode == 0 and b"signatures OK" in done.stdout:
                return key
        raise Refused(f"{path.name} is not signed by a trusted key")

    def close(self):
        subprocess.run(["gpgconf", "--homedir", self.home, "--kill", "all"], capture_output=True, check=False)


def repository_number(name):
    """REPOSITORY_VERSION in the name of a published file."""
    matches = (pattern.fullmatch(name) for pattern in NAMES.values())
    return next(int(match["version"]) for match in matches if match)


def check_repository_version(config, state):
    """Installed systems do not go back to a lower version of the package with the address and the keys."""
    published = [name for name, row in state.get("packages", {}).items() if row["name"] == REPOSITORY]
    before = max(map(repository_number, published), default=0)
    if int(config["REPOSITORY_VERSION"]) < before:
        raise Refused(f"REPOSITORY_VERSION {config['REPOSITORY_VERSION']} is lower than the published {before}")


def build_repository_package(config, families, signer, folder):
    """Adds the package that brings the address and the keys to the users."""
    folder.mkdir()
    run("bash", HERE / "build_package.sh", config, signer.public, folder, *signer.trusted)
    for path in folder.iterdir():
        for family, pattern in NAMES.items():
            if pattern.fullmatch(path.name):
                families[family][REPOSITORY] = path
    if any(REPOSITORY not in files for files in families.values()):
        raise Refused(f"{REPOSITORY} was not built for every family")


def collect(families, state, published, packages, signer, work):
    """Puts every package file into `packages`: the published one where there is one, or a new one."""
    rows = {}
    known = {**state.get("previous", {}), **state.get("packages", {})}
    for family, files in families.items():
        for name, path in files.items():
            source, target = sha256(path), packages / path.name
            row = known.get(path.name)
            if row:
                if row["source"] != source:
                    remedy = ("raise REPOSITORY_VERSION in repository.conf" if name == REPOSITORY else
                              "build the packages with the next --release number")
                    raise Refused(f"{path.name} is published already with other contents: {remedy}")
                shutil.copyfile(published / path.name, target)
                if sha256(target) != row["sha256"]:
                    raise Refused(f"the published {path.name} is not the file that was published")
                if family == "rpm":
                    try:
                        signer.rpm_key(target, work)
                    except Refused as refusal:
                        raise Refused(f"{refusal}, and a published file is never replaced: keep the old key in the key "
                                      "file, or build the packages with the next --release number") from refusal
            else:
                shutil.copyfile(path, target)
                if family == "rpm":
                    signer.sign_rpm(target)
            rows[path.name] = {"family": family, "name": name, "sha256": sha256(target), "source": source}
    return rows


# --------------------------------------------------------------------------- repositories

def link_files(rows, family, packages, folder):
    folder.mkdir()
    for name, row in rows.items():
        if row["family"] == family:
            os.link(packages / name, folder / name)
    return folder


def apt_lists(in_release):
    """{path: sha256} of the lists an InRelease file names."""
    found = re.search(r"^SHA256:\n((?: .*\n)+)", in_release.read_text(), re.MULTILINE)
    return {path: digest for digest, _, path in (line.split() for line in found[1].splitlines())}


def build_apt(rows, packages, current, site, signer, time, work, config):
    pool = link_files(rows, "deb", packages, work / "deb")
    suite, lists = site / "apt/dists/stable", "main/binary-amd64"
    by_hash = suite / lists / "by-hash/SHA256"
    by_hash.mkdir(parents=True)
    text = run("apt-ftparchive", "packages", ".", cwd=pool).replace(b"\nFilename: ./", b"\nFilename: ")
    (suite / lists / "Packages").write_bytes(text)
    (suite / lists / "Packages.gz").write_bytes(gzip.compress(text, mtime=0))
    options = {"Origin": "Wallarium", "Label": "Wallarium", "Suite": "stable", "Codename": "stable",
               "Architectures": "amd64", "Components": "main", "Acquire-By-Hash": "yes",
               "Description": "Wallarium packages"}
    release = run("apt-ftparchive", *(f"-oAPT::FTPArchive::Release::{key}={value}" for key, value in options.items()),
                  "-oAPT::FTPArchive::MD5=0", "-oAPT::FTPArchive::SHA1=0", "-oAPT::FTPArchive::SHA512=0",
                  "release", ".", cwd=suite, env={**os.environ, "SOURCE_DATE_EPOCH": str(time)})
    (work / "Release").write_bytes(release)
    signer.sign(work / "Release", suite / "InRelease", "--clear-sign")
    for path, digest in apt_lists(suite / "InRelease").items():
        shutil.copyfile(suite / path, by_hash / digest)
    old = current / "apt/dists/stable"
    if (old / "InRelease").is_file():
        for path, digest in apt_lists(old / "InRelease").items():
            if not (by_hash / digest).exists():
                shutil.copyfile(old / path, by_hash / digest)
    # The lists come from the site and the packages from the GitHub release.
    (site / "apt/mirrors.txt").write_text(
        f"{config['SITE_URL']}/apt/\ttype:index\n{config['PACKAGES_URL']}/\ttype:deb\n")


def build_rpm(rows, packages, current, site, signer, time, work, config):
    pool = link_files(rows, "rpm", packages, work / "rpm")
    folder = site / "rpm" / str(time)
    if (current / "rpm" / str(time)).exists():
        raise Refused(f"rpm/{time} exists already")
    run("createrepo_c", "--quiet", "--no-database", "--revision", time, "--set-timestamp-to-revision",
        "--baseurl", config["PACKAGES_URL"] + "/", "--outputdir", work, pool)
    folder.mkdir(parents=True)
    shutil.move(work / "repodata", folder / "repodata")
    repomd = folder / "repodata/repomd.xml"
    signer.sign(repomd, f"{repomd}.asc", "--armor", "--detach-sign")
    (site / "rpm/mirrorlist").write_text(f"{config['SITE_URL']}/rpm/{time}/\n")
    if (current / "rpm/mirrorlist").is_file():
        previous = (current / "rpm/mirrorlist").read_text().strip().rstrip("/").rsplit("/", 1)[1]
        shutil.copytree(current / "rpm" / previous, site / "rpm" / previous)


def build_pacman(rows, packages, site, signer, work):
    pool = link_files(rows, "pacman", packages, work / "pacman")
    files = sorted(pool.iterdir())
    for path in files:
        signer.sign(path, f"{path}.sig", "--detach-sign")
    # The signature of each package goes into the database.
    run("repo-add", "wallarium.db.tar.gz", *(path.name for path in files), cwd=pool)
    folder = site / "pacman/x86_64"
    folder.mkdir(parents=True)
    for name in ("wallarium.db", "wallarium.files"):
        shutil.copyfile(pool / f"{name}.tar.gz", folder / name)
        signer.sign(folder / name, folder / f"{name}.sig", "--detach-sign")


def build_script(archive, version, config, rows, packages, signer, site, work):
    """install.sh, and next to it the uninstaller for a copy in the home directory."""
    top = f"wallarium-{version[0]}-x86_64-linux"
    folder = site / "home" / version[0]
    folder.mkdir(parents=True)
    names = {"uninstall.sh": f"{top}/uninstall.sh", "leftovers.sh": f"{top}/share/installer/leftovers.sh"}
    run("tar", "--zstd", "-xf", archive, "-C", work, *names.values())
    for name, path in names.items():
        shutil.copyfile(work / path, folder / name)
    values = {"VERSION": version[0], "FINGERPRINT": signer.fingerprint,
              "ALL_KEYS": " ".join([*signer.trusted, *config["RETIRED_KEYS"].split()]),
              "SITE_URL": config["SITE_URL"], "PACKAGES_URL": config["PACKAGES_URL"],
              "ARCHIVES_URL": config["ARCHIVES_URL"], "REPOSITORY_VERSION": config["REPOSITORY_VERSION"],
              "ARCHIVE_SHA256": sha256(archive), "UNINSTALL_SHA256": sha256(folder / "uninstall.sh"),
              "LEFTOVERS_SHA256": sha256(folder / "leftovers.sh")}
    for name, row in rows.items():
        if row["name"] == REPOSITORY:
            values[f"REPOSITORY_{row['family'].upper()}"] = f"{name} {row['sha256']}"
            # Under a lasting name, for those who install it by hand.
            shutil.copyfile(packages / name, site / f"{REPOSITORY}.{SUFFIX[row['family']]}")
    text = (HERE / "install.sh.in").read_text()
    for name, value in values.items():
        if f"@{name}@" not in text:
            raise Refused(f"install.sh.in: @{name}@ is missing")
        text = text.replace(f"@{name}@", value)
    if left := re.search(r"@[A-Z0-9_]+@", text):
        raise Refused(f"install.sh.in: {left[0]} has no value")
    (site / "install.sh").write_text(text)
    run("sh", "-n", site / "install.sh")


# --------------------------------------------------------------------------- the check of the result

def verify(site, packages, state, signer, work, config):
    """What a client does: from the signature through the metadata to the package files."""
    expected = {name: row["sha256"] for name, row in state["packages"].items()}
    found = {}

    suite = site / "apt/dists/stable"
    signer.verify(suite / "InRelease")
    for path, digest in apt_lists(suite / "InRelease").items():
        if sha256(suite / path) != digest or sha256((suite / path).parent / "by-hash/SHA256" / digest) != digest:
            raise Refused(f"apt: {path} does not match InRelease")
    text = (suite / "main/binary-amd64/Packages").read_text()
    for entry in text.strip().split("\n\n"):
        fields = dict(re.findall(r"^([A-Za-z0-9-]+): (.*)$", entry, re.MULTILINE))
        found[fields["Filename"]] = fields["SHA256"]

    folder = site / "rpm" / (site / "rpm/mirrorlist").read_text().strip().rstrip("/").rsplit("/", 1)[1] / "repodata"
    signer.verify(folder / "repomd.xml.asc", folder / "repomd.xml")
    space = {"r": "http://linux.duke.edu/metadata/repo", "c": "http://linux.duke.edu/metadata/common"}
    for data in xml.etree.ElementTree.parse(folder / "repomd.xml").getroot().findall("r:data", space):
        path = folder.parent / data.find("r:location", space).get("href")
        if sha256(path) != data.find("r:checksum", space).text:
            raise Refused(f"rpm: {path.name} does not match repomd.xml")
        if data.get("type") == "primary":
            root = xml.etree.ElementTree.fromstring(gzip.decompress(path.read_bytes()))
            for package in root.findall("c:package", space):
                location = package.find("c:location", space)
                if location.get("{http://www.w3.org/XML/1998/namespace}base") != config["PACKAGES_URL"] + "/":
                    raise Refused("rpm: a package does not come from the release")
                found[location.get("href")] = package.find("c:checksum", space).text
    for name in expected:
        if name.endswith(".rpm"):
            signer.rpm_key(packages / name, work)

    folder = site / "pacman/x86_64"
    for name in ("wallarium.db", "wallarium.files"):
        signer.verify(folder / f"{name}.sig", folder / name)
    with tarfile.open(folder / "wallarium.db") as database:
        for member in database.getmembers():
            if not member.name.endswith("/desc"):
                continue
            fields = dict(re.findall(r"^%([A-Z0-9]+)%\n(.*)$", database.extractfile(member).read().decode(),
                                     re.MULTILINE))
            signature = work / "package.sig"
            signature.write_bytes(base64.b64decode(fields["PGPSIG"]))
            signer.verify(signature, packages / fields["FILENAME"])
            found[fields["FILENAME"]] = fields["SHA256SUM"]

    actual = {path.name: sha256(path) for path in packages.iterdir()}
    if not found == expected == actual:
        raise Refused(f"the metadata and the package files differ:\n{found}\n{expected}\n{actual}")


def build(options):
    site, packages = pathlib.Path(options.site), pathlib.Path(options.packages)
    current, published = pathlib.Path(options.current), pathlib.Path(options.published)
    families, archive, version = read_files(options.files)
    config = read_config(options.config)
    state = json.loads((current / STATE).read_text()) if (current / STATE).is_file() else {}
    with tempfile.TemporaryDirectory(prefix="work.", dir=packages.parent) as name:
        work = pathlib.Path(name)
        signer = Signer(pathlib.Path(options.keyring), options.gnupg_home, options.key, options.passphrase_file)
        try:
            check_successor(state, version)
            check_repository_version(config, state)
            build_repository_package(options.config, families, signer, work / "repository")
            rows = collect(families, state, published, packages, signer, work)
            build_apt(rows, packages, current, site, signer, options.time, work, config)
            build_rpm(rows, packages, current, site, signer, options.time, work, config)
            build_pacman(rows, packages, site, signer, work)
            build_script(archive, version, config, rows, packages, signer, site, work)
            if state and state["version"] != version[0]:
                shutil.copytree(current / "home" / state["version"], site / "home" / state["version"])
            # The files of the previous publication stay in the release: a system may still have its lists.
            result = {"version": version[0], "release": version[1], "key": signer.fingerprint, "time": options.time,
                      "archive": {"name": archive.name, "sha256": sha256(archive)}, "packages": rows,
                      "previous": state.get("packages", {})}
            (site / STATE).write_text(json.dumps(result, indent=1, sort_keys=True) + "\n")
            (site / ".nojekyll").touch()
            verify(site, packages, result, signer, work, config)
        finally:
            signer.close()
    print(f"wallarium {version[0]}-{version[1]}, signed by {signer.fingerprint}: signatures, lists and files agree")


def main():
    parser = argparse.ArgumentParser()
    for name in ("files", "current", "published", "config", "key", "gnupg-home", "keyring", "site", "packages"):
        parser.add_argument("--" + name, required=True)
    parser.add_argument("--passphrase-file")
    parser.add_argument("--time", type=int, required=True)
    try:
        build(parser.parse_args())
    except Refused as refusal:
        sys.exit(f"build_site.py: {refusal}")


if __name__ == "__main__":
    main()
