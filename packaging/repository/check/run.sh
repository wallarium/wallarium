#!/bin/bash
# Checks the repositories and install.sh in clean containers, with throwaway keys and a local server in
# the place of GitHub; nothing leaves this machine:
#   run.sh --files DIR --next-files DIR [--out DIR] [IMAGE...]
# The two directories hold two releases for publish.sh, the older one first: two versions, or the same archive
# packed with --release 1 and --release 2. MIRROR replaces the mirror list of Fedora. Needs podman, openssl, gpg and git.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
root=$(cd "$here/../../.." && pwd -P)
out=$root/target/repository-check files=() images=()
while [ $# -gt 0 ]; do
	case $1 in
	--files) files[1]=$(realpath "$2"); shift 2 ;;
	--next-files) files[2]=$(realpath "$2"); shift 2 ;;
	--out) out=$(realpath -m "$2"); shift 2 ;;
	-*) echo "run.sh: unknown option $1" >&2; exit 2 ;;
	*) images+=("$1"); shift ;;
	esac
done
[ -n "${files[1]:-}" ] && [ -n "${files[2]:-}" ] || { echo "run.sh: --files and --next-files are required" >&2; exit 2; }
[ ${#images[@]} -gt 0 ] || images=(docker.io/library/{ubuntu:24.04,ubuntu:26.04,debian:13,archlinux:latest} registry.fedoraproject.org/fedora:44)

rm -rf "$out"
mkdir -p "$out/www/archives" "$out/tls"
network=wallarium-check-$$
cleanup() {
	podman rm -f -t 0 "$network" "$network-session" >/dev/null 2>&1 || true
	podman rmi -f "$network" >/dev/null 2>&1 || true
	podman network rm -f "$network" >/dev/null 2>&1 || true
}
trap cleanup EXIT

# The key of the repository, the one that takes over from it, and somebody else's.
for name in key next foreign; do
	mkdir -m 0700 "$out/$name"
	gpg --homedir "$out/$name" --batch --quiet --passphrase '' --quick-generate-key "Check $name" rsa4096 sign never
	gpg --homedir "$out/$name" --armor --export >"$out/$name.asc"
	gpgconf --homedir "$out/$name" --kill all
done
cat "$out/key.asc" "$out/next.asc" >"$out/key-next.asc"
cat "$out/next.asc" "$out/key.asc" >"$out/next-key.asc"

# NAME VERSION [SED EXPRESSION...]: repository.conf with other values.
config() {
	local name=$1 version=$2 expressions=()
	shift 2
	for expression in "$@"; do expressions+=(-e "$expression"); done
	sed -e "s|^REPOSITORY_VERSION=.*|REPOSITORY_VERSION=$version|" "${expressions[@]}" "$here/../repository.conf" >"$out/$name.conf"
}
config first 1
config both 2
config taken-over 3
config moved 4 's|^SITE_URL=.*|SITE_URL=https://new.wallarium.test/site|' \
	's|^PACKAGES_URL=.*|PACKAGES_URL=https://new.wallarium.test/files|' \
	"s|^RETIRED_KEYS=.*|RETIRED_KEYS=$(gpg --with-colons --show-keys "$out/key.asc" 2>/dev/null | awk -F: '$1 == "fpr" { print $10; exit }')|"

# PUBLICATION FILES GNUPG_HOME PUBLIC_KEYS CONFIGURATION: prepares it after the last one that was published.
mkdir "$out/published"
prepare() {
	"$here/../publish.sh" prepare --files "$2" --gnupg-home "$out/$3" --key "$out/$4.asc" --config "$out/$5.conf" \
		--out "$out/work" --remote "$out/remote.git" --published "$out/published"
	mkdir "$out/www/$1"
	cp -Rl "$out/work/site" "$out/work/packages" "$out/www/$1/"
}
publish() {
	find "$out/work/current" -mindepth 1 -maxdepth 1 ! -name .git -exec rm -rf {} +
	cp -R "$out/work/site/." "$out/work/current/"
	git -C "$out/work/current" add -A
	git -C "$out/work/current" -c user.name=check -c user.email=check@localhost commit --quiet -m check
	git -C "$out/work/current" push --quiet origin HEAD:refs/heads/gh-pages
	cp -Rlf "$out/work/packages/." "$out/published/"
}
git init --quiet --bare "$out/remote.git"
prepare foreign "${files[2]}" foreign foreign first
prepare 1 "${files[1]}" key key first
publish
prepare 2 "${files[2]}" key key first

# The way from one key to another and to another address: both keys are trusted; the new one signs; the old one is
# retired and the address changes.
prepare both "${files[1]}" key key-next both
publish
prepare taken-over "${files[2]}" next next-key taken-over
publish
prepare moved "${files[2]}" next next moved

# FILE...: changes a few bytes in the middle; one byte could be the right one by chance.
damage() {
	for file in "$@"; do
		cp "$file" "$file.new"
		mv "$file.new" "$file"
		printf 'changed' | dd of="$file" bs=1 seek=$(($(stat -c %s "$file") / 2)) conv=notrunc status=none
	done
}
# The right script meets lists signed with another key.
cp --remove-destination "$out/www/2/site/install.sh" "$out/www/foreign/site/"
cp --remove-destination "$out"/www/2/packages/wallarium-repository* "$out/www/foreign/packages/"
# Signed lists that somebody changed.
cp -Rl "$out/www/2" "$out/www/lists"
sed -i 's/^Description: .*/Description: changed/' "$out/www/lists/site/apt/dists/stable/InRelease"
sed -i 's|</repomd>|<!-- changed --></repomd>|' "$out"/www/lists/site/rpm/*/repodata/repomd.xml
cp --remove-destination "$out/www/1/site/pacman/x86_64/wallarium.db" "$out/www/lists/site/pacman/x86_64/wallarium.db"
# The right lists with changed packages, and a changed package that adds the repository.
cp -Rl "$out/www/2" "$out/www/packages"
cp -Rl "$out/www/2" "$out/www/repository"
damage "$out"/www/packages/packages/wallarium[_-][0-9cw]* "$out"/www/repository/packages/wallarium-repository*
for set in 1 2; do cp "${files[set]}"/wallarium-*-x86_64-linux.tar.zst "$out/www/archives/"; done

hosts=(wallarium.github.io github.com release-assets.githubusercontent.com new.wallarium.test)
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=wallarium check" -keyout "$out/tls/key.pem" -out "$out/tls/ca.pem" \
	-addext "subjectAltName=DNS:${hosts[0]},DNS:${hosts[1]},DNS:${hosts[2]},DNS:${hosts[3]}" 2>/dev/null
mkdir "$out/client"
cp "$out/tls/ca.pem" "$out/key.asc" "$out/next.asc" "$root/docs/user/install.md" "$out/client/"
for set in 1 2; do
	name=$(basename "${files[set]}"/wallarium_*_amd64.deb _amd64.deb)
	echo "${name#wallarium_}"
done >"$out/client/versions"
gpg --with-colons --show-keys "$out/next.asc" 2>/dev/null | awk -F: '$1 == "fpr" { print $10; exit }' >"$out/client/next.fingerprint"
# A version of wallarium with another autostart file, for dnf; client.sh makes those for dpkg and pacman itself.
snapshot=$(sed -n 's/^ARG SNAPSHOT=//p' "$root/packaging/linux/build/Containerfile")
podman run --rm --network none --security-opt label=disable -v "$root:/src:ro" -v "${files[2]}:/in:ro" -v "$out/client:/out" \
	"localhost/wallarium-packages:$snapshot" bash -euc '
		mkdir /tmp/stage
		bsdtar -xf /in/wallarium-[0-9]*.x86_64.rpm -C /tmp/stage
		echo "# another version" >>/tmp/stage/etc/xdg/autostart/wallarium.desktop
		rpmbuild -bb --quiet --define "_topdir /tmp/rpm" --define "stage /tmp/stage" --define "pkg_version $1" \
			--define "pkg_release 99" /src/packaging/linux/packages/wallarium.spec
		cp /tmp/rpm/RPMS/x86_64/*.rpm /out/other-version.rpm' bash "$(sed -n '2s/-.*//p' "$out/client/versions")"
podman network create "$network" >/dev/null
podman run -d --name "$network" --network "$network" --security-opt label=disable -v "$here/serve.py:/serve.py:ro" \
	-v "$out/tls:/tls:ro" -v "$out/www:/www:ro" "localhost/wallarium-packages:$snapshot" \
	python3 /serve.py /tls/ca.pem /tls/key.pem /www >/dev/null
address=$(podman inspect --format "{{(index .NetworkSettings.Networks \"$network\").IPAddress}}" "$network")

add_hosts=()
for host in "${hosts[@]}"; do add_hosts+=("--add-host=$host:$address"); done

failed=0
common=(--rm --user root --network "$network" "${add_hosts[@]}" --security-opt label=disable -e MIRROR="${MIRROR:-}"
	-v "$out/client:/check:ro" -v "$here:/scripts:ro")
for image in "${images[@]}"; do
	podman run --init --tmpfs /full-tmp:rw,size=1m,mode=1777 --tmpfs /full-etc:rw,size=16m,mode=0755 "${common[@]}" "$image" bash /scripts/client.sh || failed=1
	# The same image with systemd as the first process.
	podman build -q --build-arg "BASE=$image" --build-arg "MIRROR=${MIRROR:-}" -t "$network" -f "$here/Containerfile" "$here" >/dev/null
	podman run -d --systemd=always --name "$network-session" "${common[@]}" "$network" >/dev/null
	podman exec "$network-session" bash /scripts/session.sh || failed=1
	podman rm -f -t 0 "$network-session" >/dev/null 2>&1 || true
	podman rmi -f "$network" >/dev/null 2>&1 || true
done
[ "$failed" = 0 ] && echo "all checks passed" || { echo "there are failed checks"; exit 1; }
