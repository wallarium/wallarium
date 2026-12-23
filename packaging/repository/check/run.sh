#!/bin/bash
# Checks the repositories and install.sh in clean containers, with a throwaway key and a local server in
# the place of GitHub; nothing leaves this machine:
#   run.sh --files DIR --next-files DIR [--out DIR] [IMAGE...]
# The two directories hold two releases for publish.sh, for example the same archive packed with
# --release 1 and --release 2. MIRROR replaces the mirror list of Fedora. Needs podman, openssl, gpg and git.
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

# Two keys: the right one and somebody else's.
for name in key foreign; do
	mkdir -m 0700 "$out/$name"
	gpg --homedir "$out/$name" --batch --quiet --passphrase '' --quick-generate-key "Check $name" rsa4096 sign never
	gpg --homedir "$out/$name" --armor --export >"$out/$name.asc"
	gpgconf --homedir "$out/$name" --kill all
done

# PUBLICATION FILES KEY: prepares it; the site is committed only by the caller.
prepare() {
	mkdir -p "$out/www/$1" "$out/www/1/packages"
	"$here/../publish.sh" prepare --files "$2" --gnupg-home "$out/$3" --key "$out/$3.asc" --out "$out/work" \
		--remote "$out/remote.git" --published "$out/www/1/packages"
	cp -R "$out/work/site" "$out/work/packages" "$out/www/$1/"
}
git init --quiet --bare "$out/remote.git"
prepare foreign "${files[2]}" foreign
prepare 1 "${files[1]}" key
cp -R "$out/work/site/." "$out/work/current/"
git -C "$out/work/current" add -A
git -C "$out/work/current" -c user.name=check -c user.email=check@localhost commit --quiet -m 1
git -C "$out/work/current" push --quiet origin HEAD:refs/heads/gh-pages
prepare 2 "${files[2]}" key
# The script with the right key meets repositories signed with the other one.
cp "$out/www/2/site/install.sh" "$out/www/foreign/site/"

# Signed lists that somebody changed, and the right lists with changed package files.
cp -R "$out/www/2" "$out/www/lists"
sed -i 's/^Description: .*/Description: changed/' "$out/www/lists/site/apt/dists/stable/InRelease"
sed -i 's|</repomd>|<!-- changed --></repomd>|' "$out"/www/lists/site/rpm/*/repodata/repomd.xml
cp "$out/www/1/site/pacman/x86_64/wallarium.db" "$out/www/lists/site/pacman/x86_64/wallarium.db"
cp -R "$out/www/2" "$out/www/packages"
for file in "$out"/www/packages/packages/*; do
	printf 'X' | dd of="$file" bs=1 seek=$(($(stat -c %s "$file") / 2)) conv=notrunc status=none
done
cp "${files[2]}"/wallarium-*-x86_64-linux.tar.zst "$out/www/archives/"

hosts=(wallarium.github.io github.com release-assets.githubusercontent.com)
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=wallarium check" -keyout "$out/tls/key.pem" -out "$out/tls/ca.pem" \
	-addext "subjectAltName=DNS:${hosts[0]},DNS:${hosts[1]},DNS:${hosts[2]}" 2>/dev/null
mkdir "$out/client"
cp "$out/tls/ca.pem" "$out/client/"
podman network create "$network" >/dev/null
snapshot=$(sed -n 's/^ARG SNAPSHOT=//p' "$root/packaging/linux/build/Containerfile")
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
