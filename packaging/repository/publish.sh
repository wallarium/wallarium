#!/bin/sh
# Publish a release in the apt, dnf and pacman repositories (packaging/repository/README.md).
#
#   publish.sh prepare --files DIR --gnupg-home DIR [--passphrase-file FILE] [--out DIR]
#       builds and checks everything in DIR (default target/repository); nothing leaves this machine
#   publish.sh push [--out DIR]
#       puts the prepared files on GitHub and checks what users get
#
#   publish.sh fingerprint
#       writes the fingerprint of wallarium.asc into README.md and README.ru.md
#
#   --files DIR            the release archive, the deb, rpm and pacman packages and their .sha256 files,
#                          as packaging/linux/build-packages.sh made them
#   --gnupg-home DIR       GnuPG home with the private key; it is only read
#   --passphrase-file FILE passphrase of the key, if it has one
#   --key FILE             public key (default: wallarium.asc next to this script)
#   --config FILE          the addresses (default: repository.conf next to this script)
#   --remote URL           git repository whose gh-pages branch is the site (default: origin of this checkout)
#   --published DIR        already published package files are taken from here instead of the network
# Needs podman, git and gpg; push also needs gh (logged in) and curl.
set -eu
umask 022

REPOSITORY=wallarium/wallarium
RELEASE=packages

say() { printf '%s\n' "$*"; }
die() { printf 'publish.sh: %s\n' "$*" >&2; exit 1; }
usage() { sed -n '2,/^# Needs/s/^# \{0,1\}//p' "$0"; }
dir() { [ -d "$1" ] || die "no such directory: $1"; (CDPATH='' cd -- "$1" && pwd -P); }
file() { [ -f "$1" ] || die "no such file: $1"; printf '%s/%s' "$(dir "$(dirname -- "$1")")" "$(basename -- "$1")"; }
digest() { sha256sum "$1" | cut -d' ' -f1; }

root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd -P)
here=$root/packaging/repository
command=${1:-}
[ $# = 0 ] || shift
files='' gnupg='' passphrase='' key=$here/wallarium.asc config=$here/repository.conf out=$root/target/repository published=''
remote=$(git -C "$root" remote get-url origin 2>/dev/null || true)
while [ $# -gt 0 ]; do
	[ $# -ge 2 ] || die "$1 needs a value"
	case $1 in
	--files) files=$(dir "$2") ;;
	--gnupg-home) gnupg=$(dir "$2") ;;
	--passphrase-file) passphrase=$(file "$2") ;;
	--key) key=$(file "$2") ;;
	--config) config=$(file "$2") ;;
	--out) mkdir -p "$2"; out=$(dir "$2") ;;
	--remote) remote=$2 ;;
	--published) published=$(dir "$2") ;;
	*) die "unknown option: $1" ;;
	esac
	shift 2
done

# shellcheck source=packaging/repository/repository.conf
. "$config"

# Lines "name sha256" of the package files in the state file $1, part $2.
listed() {
	python3 -I -c 'import json, sys
for name, row in sorted(json.load(open(sys.argv[1]))[sys.argv[2]].items()): print(name, row["sha256"])' "$1" "$2"
}
field() {
	python3 -I -c 'import json, sys
value = json.load(open(sys.argv[1]))
for name in sys.argv[2:]: value = value[name]
print(value)' "$@"
}

# The commit of the site on GitHub; nothing before the first publication. The branch is absent only then: any
# other failure must not look like that.
site_commit() {
	status=0
	heads=$(git ls-remote --exit-code --heads "$1" refs/heads/gh-pages) || status=$?
	case $status in 0) printf '%s\n' "${heads%%[!0-9a-f]*}" ;; 2) ;; *) die "cannot read $1" ;; esac
}

key_fingerprint() {
	[ -f "$key" ] || die "$key is missing: the public key belongs into this repository"
	gpg --batch --with-colons --show-keys "$key" 2>/dev/null | awk -F: '$1 == "fpr" { print $10; exit }'
}

# The place in both README files where the fingerprint is.
MARK='<!-- key fingerprint -->'
fingerprint() {
	value=$(key_fingerprint)
	[ -n "$value" ] || die "$key is not a public key"
	for readme in "$root/README.md" "$root/README.ru.md"; do
		[ "$(grep -c "\`[^\`]*\`$MARK" "$readme")" = 1 ] || die "$readme has no single place for the fingerprint: \`…\`$MARK"
		sed -i "s/\`[^\`]*\`$MARK/\`$value\`$MARK/" "$readme"
	done
	say "$value"
}

prepare() {
	[ -n "$files" ] || die "--files is required"
	[ -n "$gnupg" ] || die "--gnupg-home is required"
	[ -n "$remote" ] || die "this checkout has no remote named origin: give --remote"
	value=$(key_fingerprint)
	if [ "$key" = "$here/wallarium.asc" ]; then
		for readme in "$root/README.md" "$root/README.ru.md"; do
			grep -qF "\`$value\`$MARK" "$readme" || die "$readme does not name the key $value: run 'publish.sh fingerprint' and commit"
		done
	fi
	case $gnupg/ in "$root"/*) die "the private key must not lie in the source tree" ;; esac

	mkdir -p "$out"
	rm -rf "$out/current" "$out/published" "$out/site" "$out/packages" "$out"/work.*
	mkdir "$out/published" "$out/site" "$out/packages"
	site_commit "$remote" >"$out/base"
	if [ -s "$out/base" ]; then
		git clone --quiet --depth 1 --branch gh-pages "$remote" "$out/current"
		git -C "$out/current" rev-parse HEAD >"$out/base"
	else
		say "no gh-pages branch yet: this is the first publication"
		git init --quiet --initial-branch gh-pages "$out/current"
		git -C "$out/current" remote add origin "$remote"
	fi
	if [ -f "$out/current/published.json" ]; then
		listed "$out/current/published.json" packages >"$out/published.list"
		while read -r name sum; do
			case $name in wallarium-repository*) ;; *) [ -f "$files/$name" ] || continue ;; esac
			if [ -n "$published" ]; then
				cp "$published/$name" "$out/published/$name"
			else
				say "downloading the published $name"
				curl -fsSL --retry 3 -o "$out/published/$name" "$PACKAGES_URL/$name"
			fi
			[ "$(digest "$out/published/$name")" = "$sum" ] || die "the published $name is not the file that was published"
		done <"$out/published.list"
	fi

	base=$(sed -n 's/^FROM //p' "$root/packaging/linux/build/Containerfile")
	snapshot=$(sed -n 's/^ARG SNAPSHOT=//p' "$root/packaging/linux/build/Containerfile")
	image=localhost/wallarium-packages:$snapshot
	podman build -q --build-arg "BASE=$base" --build-arg "SNAPSHOT=$snapshot" -t "$image" \
		"$root/packaging/linux/packages" >/dev/null
	set -- "$image" python3 -I -B /src/packaging/repository/build_site.py --files /files --current /out/current --published /out/published \
		--config /repository.conf --key /key.asc --gnupg-home /gnupg --keyring /keyring --time "$(date +%s)" --site /out/site --packages /out/packages
	if [ -n "$passphrase" ]; then
		set -- -v "$passphrase:/passphrase:ro" "$@" --passphrase-file /passphrase
	fi
	# The copy of the private key is in the memory of the container and goes with it, however it ends.
	podman run --rm --init --network none --security-opt label=disable --tmpfs /keyring:rw,mode=0700 -v "$root:/src:ro" -v "$config:/repository.conf:ro" -v "$files:/files:ro" \
		-v "$gnupg:/gnupg:ro" -v "$key:/key.asc:ro" -v "$out:/out" "$@"
	say "prepared: $out/site and $out/packages; publish them with: publish.sh push --out $out"
}

# name state digest of every file in the release $1.
assets() {
	gh api --paginate "repos/$REPOSITORY/releases/tags/$1" --jq '.assets[] | "\(.name) \(.state) \(.digest)"'
}

# The site has the prepared files $1.
served() {
	same=0
	for path in $1; do
		{ curl -fsSL -o "$out/served" "$SITE_URL/$path" && cmp -s "$out/served" "$out/site/$path"; } || same=1
	done
	return "$same"
}

push() {
	state=$out/site/published.json
	[ -f "$state" ] || die "nothing is prepared in $out"
	version=$(field "$state" version)
	archive=$(field "$state" archive name)
	# The site is the one that 'prepare' saw, or already the new one: an earlier push broke off after it.
	live=$(site_commit "$(git -C "$out/current" remote get-url origin)")
	if [ "$live" != "$(cat "$out/base")" ] &&
		[ "$live" != "$(git -C "$out/current" rev-parse -q --verify HEAD || true)" ]; then
		die "the site changed after 'prepare': run it again"
	fi
	: >"$out/live.list"
	if [ -n "$live" ]; then
		git -C "$out/current" show "$live:published.json" >"$out/live.json"
		{ listed "$out/live.json" packages; listed "$out/live.json" previous; } >"$out/live.list"
	fi

	# install.sh names the archive of the release for systems without a repository.
	assets "v$version" | grep -qxF "$archive uploaded sha256:$(field "$state" archive sha256)" ||
		die "release v$version does not have this $archive: publish the release first"

	# 1. The files, before anything names them. A prerelease that is not "latest", so the link to the
	#    latest version keeps leading to the program.
	gh release view "$RELEASE" -R "$REPOSITORY" >/dev/null 2>&1 ||
		gh release create "$RELEASE" -R "$REPOSITORY" --prerelease --latest=false --title "Package repository files" \
			--notes "Files of the apt, dnf and pacman repositories. To install Wallarium, follow the [installation guide](https://github.com/$REPOSITORY/blob/main/docs/user/install.md); the versions are listed in the other releases."
	listed "$state" packages >"$out/packages.list"
	assets "$RELEASE" >"$out/assets.list"
	while read -r name sum; do
		grep -qxF "$name uploaded sha256:$sum" "$out/assets.list" && continue
		if grep -q "^$name " "$out/live.list"; then
			die "the release has another $name: a published file is never replaced; raise the --release number of the packages"
		fi
		# Left by an upload that broke off, or by a publication whose site was never published: nobody has
		# lists that name it.
		! grep -q "^$name " "$out/assets.list" || gh release delete-asset "$RELEASE" "$name" -R "$REPOSITORY" --yes </dev/null
		say "uploading $name"
		gh release upload "$RELEASE" "$out/packages/$name" -R "$REPOSITORY" </dev/null
	done <"$out/packages.list"
	assets "$RELEASE" >"$out/assets.list"
	while read -r name sum; do
		grep -qxF "$name uploaded sha256:$sum" "$out/assets.list" || die "$name did not arrive intact"
		curl -fsIL --retry 3 -o /dev/null "$PACKAGES_URL/$name" || die "$PACKAGES_URL/$name cannot be downloaded"
	done <"$out/packages.list"

	# 2. The site, in one step. The project page (index.html, ru, page) is published apart from the releases
	#    and stays as it is.
	find "$out/current" -mindepth 1 -maxdepth 1 ! -name .git ! -name index.html ! -name ru ! -name page -exec rm -rf {} +
	cp -R "$out/site/." "$out/current/"
	git -C "$out/current" add -A
	if ! git -C "$out/current" diff --cached --quiet; then
		git -C "$out/current" -c user.name="$(git -C "$root" config user.name)" \
			-c user.email="$(git -C "$root" config user.email)" commit --quiet -m "Wallarium $version"
	fi
	[ "$live" = "$(git -C "$out/current" rev-parse HEAD)" ] ||
		git -C "$out/current" push --quiet origin HEAD:refs/heads/gh-pages

	gh api "repos/$REPOSITORY/pages" >/dev/null 2>&1 ||
		gh api -X POST "repos/$REPOSITORY/pages" -f "source[branch]=gh-pages" -f "source[path]=/" >/dev/null

	# 3. What users get.
	say "waiting for $SITE_URL"
	serial=$(field "$state" time)
	for paths in install.sh published.json apt/mirrors.txt apt/dists/stable/InRelease rpm/mirrorlist \
		"rpm/$serial/repodata/repomd.xml" "rpm/$serial/repodata/repomd.xml.asc" \
		"pacman/x86_64/wallarium.db pacman/x86_64/wallarium.db.sig"; do
		attempt=0
		# The database and its signature always together, as pacman asks for them: a cache then drops them together.
		until served "$paths"; do
			attempt=$((attempt + 1))
			[ "$attempt" -lt 60 ] || die "$SITE_URL does not have the published $paths after 15 minutes; run push again later, and see Settings, Pages in the repository"
			sleep 15
		done
	done

	# 4. Files that neither this nor the previous publication names.
	listed "$state" previous >>"$out/packages.list"
	while read -r name _; do
		grep -q "^$name " "$out/packages.list" || gh release delete-asset "$RELEASE" "$name" -R "$REPOSITORY" --yes </dev/null
	done <"$out/assets.list"
	say "Wallarium $version is in the repositories"
}

case $command in
prepare) prepare ;;
push) push ;;
fingerprint) fingerprint ;;
-h | --help | help) usage ;;
*) usage >&2; exit 2 ;;
esac
