#!/bin/bash
# Runs as root in a clean container of a distribution, started by run.sh. Prints one line
# "PASS|FAIL name" per check. /check holds the certificate of serve.py.
export LC_ALL=C.UTF-8 DEBIAN_FRONTEND=noninteractive
SCRIPT=https://wallarium.github.io/wallarium/install.sh
failed=0
. /etc/os-release
echo "### $PRETTY_NAME"

pass() { echo "PASS $1"; }
fail() { echo "FAIL $1"; tail -n 25 /tmp/log | sed 's/^/     | /'; failed=1; }
# NAME COMMAND...: succeeds; refused NAME COMMAND...: fails.
check() { if "${@:2}" >/tmp/log 2>&1 </dev/null; then pass "$1"; else fail "$1"; fi; }
refused() { if "${@:2}" >/tmp/log 2>&1 </dev/null; then fail "$1"; else pass "$1"; fi; }
publication() { get "https://wallarium.github.io/select/$1" >/dev/null; }
script() { get "$SCRIPT" | sh -s -- "$@"; }

if command -v apt-get >/dev/null; then
	apt-get update -q >/dev/null
	# A fresh Debian has wget and no curl.
	if [ "$ID" = debian ]; then tool=wget; else tool=curl; fi
	apt-get install -y -q ca-certificates $tool >/dev/null 2>&1
	cp /check/ca.pem /usr/local/share/ca-certificates/check.crt && update-ca-certificates >/dev/null 2>&1
	version() { dpkg-query -W -f '${db:Status-Status} ${Version}' "$1" 2>/dev/null | sed -n 's/^installed //p'; }
	update() { apt-get update && apt-get upgrade -y; }
	forget() { apt-get clean; rm -f /var/lib/apt/lists/wallarium*; }
	config="/etc/apt/sources.list.d /etc/apt/keyrings"
elif command -v dnf >/dev/null; then
	# The mirror list of Fedora may be out of reach.
	[ -z "${MIRROR:-}" ] || {
		sed -i 's|^enabled=1|enabled=0|' /etc/yum.repos.d/fedora-cisco*.repo
		sed -i -e 's|^metalink=|#&|' -e "s|^#baseurl=http://download.example/pub/fedora/linux|baseurl=$MIRROR|" \
			/etc/yum.repos.d/fedora{,-updates}.repo
	}
	cp /check/ca.pem /etc/pki/ca-trust/source/anchors/ && update-ca-trust
	dnf -y install util-linux >/dev/null 2>&1
	version() { rpm -q --qf '%{VERSION}-%{RELEASE}' "$1" 2>/dev/null | grep -v 'not installed'; }
	update() { dnf -y --refresh upgrade 'wallarium*'; }
	forget() { dnf clean all; }
	config=/etc/yum.repos.d
else
	trust anchor --store /check/ca.pem
	pacman-key --init >/dev/null 2>&1
	pacman -Syu --noconfirm --needed sudo >/dev/null 2>&1
	version() { pacman -Q "$1" 2>/dev/null | cut -d' ' -f2; }
	update() { pacman -Syu --noconfirm; }
	forget() { rm -rf /var/cache/pacman/pkg/wallarium* /var/lib/pacman/sync/wallarium*; }
	config="/etc/pacman.conf /etc/pacman.d"
fi
if [ "${tool:-curl}" = wget ]; then get() { wget -qO- "$1"; }; else get() { curl -fsSL "$1"; }; fi
snapshot() { find $config -type f ! -path '*/gnupg/*' -exec sha256sum {} + | sort; }
all_at() { local name; for name in wallarium wallarium-web; do [[ $(version $name) = *"-$1" ]] || { echo "$name $(version $name)"; return 1; }; done; }
none() { [ -z "$(version wallarium)$(version wallarium-web)$(version wallarium-cef158)" ]; }

# The key of the repository is among those the package manager trusts.
trusted() {
	if command -v pacman >/dev/null; then
		pacman-key --list-keys "$fingerprint" >/dev/null 2>&1
	elif command -v rpm >/dev/null; then
		for key in $(rpm -qa --qf '%{VERSION}\n' 'gpg-pubkey*'); do [[ $fingerprint = *"${key^^}" ]] && return 0; done
		return 1
	else
		[ -e /etc/apt/keyrings/wallarium.asc ]
	fi
}
# No package, no repository, no key.
untouched() { none && [ "$(snapshot)" = "$clean" ] && ! trusted; }

publication 1
clean=$(snapshot)
get "$SCRIPT" >/tmp/install.sh
fingerprint=$(sed -n "s/^FINGERPRINT='\(.*\)'$/\1/p" /tmp/install.sh)
size=$(stat -c %s /tmp/install.sh)
broken=0
for part in 400 2000 $((size / 3)) $((size / 2)) $((size - 400)) $((size - 9)) $((size - 3)); do
	head -c "$part" /tmp/install.sh | sh >/tmp/log 2>&1 && [ "$part" -gt 1200 ] && broken=1
done
none && [ "$broken" = 0 ] && [ "$(snapshot)" = "$clean" ] && pass "a script that broke off does nothing" || fail "a script that broke off does nothing"
check "--dry-run" script --dry-run
grep -q "As root" /tmp/log && none && [ "$(snapshot)" = "$clean" ] && pass "--dry-run shows the steps and changes nothing" || fail "--dry-run shows the steps and changes nothing"

publication foreign
refused "first installation: lists signed with another key" script
untouched && pass "  nothing installed, the repository and the key are removed again" || fail "  nothing installed, the repository and the key are removed again"
publication packages
forget >/dev/null 2>&1
# dnf trusts the key as soon as it has a good file; an installation can still fail after that.
if command -v rpmkeys >/dev/null && command -v dnf >/dev/null; then
	sed -n '/BEGIN PGP/,/END PGP/p' /tmp/install.sh | sed "s/^KEY='//; s/'$//" >/tmp/key.asc
	rpmkeys --import /tmp/key.asc
	trusted || fail "  the key is trusted before"
fi
refused "first installation: changed package files" script
untouched && pass "  nothing installed, the repository and the key are removed again" || fail "  nothing installed, the repository and the key are removed again"

publication 1
forget >/dev/null 2>&1
check "installation" script
check "  packages of publication 1" all_at 1
[ -n "$(version wallarium-cef158)" ] && pass "  with the browser runtime, by default" || fail "  with the browser runtime, by default"
trusted && pass "  the key is trusted" || fail "  the key is trusted"
/usr/bin/wallarium --help >/tmp/log 2>&1 && pass "  the engine starts" || fail "  the engine starts"
installed=$(snapshot)
check "the same command again" script
[ "$(snapshot)" = "$installed" ] && all_at 1 >/dev/null && pass "  changes nothing" || fail "  changes nothing"

for broken in foreign lists packages; do
	publication $broken
	forget >/dev/null 2>&1
	update >/tmp/log 2>&1 </dev/null
	case $broken in
	foreign) name="lists signed with another key" ;;
	lists) name="lists changed after signing" ;;
	packages) name="changed package files" ;;
	esac
	all_at 1 >/dev/null && pass "update refused: $name" || fail "update refused: $name"
	grep -E '^(E|W|error|>>>)|error:|GPG|checksum' /tmp/log | tail -n 2 | sed 's/^/     > /' | cut -c1-200
done

publication 2
forget >/dev/null 2>&1
check "ordinary update of the system" update
check "  packages of publication 2" all_at 2
check "--no-web" script --no-web
[ -z "$(version wallarium-web)$(version wallarium-cef158)" ] && all=1 || all=0
[ $all = 1 ] && [ -n "$(version wallarium)" ] && pass "  removes the browser runtime only" || fail "  removes the browser runtime only"
check "the same command again" script
[ -z "$(version wallarium-web)" ] && pass "  stays without web wallpapers" || fail "  stays without web wallpapers"
check "--remove" script --remove
none && pass "  no packages left" || fail "  no packages left"
[ "$(snapshot)" = "$clean" ] && pass "  no repository left" || { diff <(echo "$clean") <(snapshot) >/tmp/log; fail "  no repository left"; }
ls -d /usr/lib/wallarium /usr/share/wallarium >/tmp/log 2>&1 && fail "  no files left" || pass "  no files left"
trusted && fail "  the key is not trusted any more" || pass "  the key is not trusted any more"
check "--remove again" script --remove

# As a user with sudo, where pacman.conf is a link to a file that only root and a group may read.
if [ -e /etc/pacman.conf ]; then
	useradd -m admin
	echo 'admin ALL=(ALL) NOPASSWD: ALL' >/etc/sudoers.d/check
	as_admin() { runuser -u admin -- env -i HOME=/home/admin PATH=/usr/bin sh -c "curl -fsSL $SCRIPT | sh -s -- $*"; }
	cp /etc/pacman.conf /etc/pacman.conf.check
	mv /etc/pacman.conf /etc/pacman.real.conf
	ln -s pacman.real.conf /etc/pacman.conf
	config_state() { readlink /etc/pacman.conf; stat -L -c '%a %U:%G' /etc/pacman.conf; sha256sum </etc/pacman.conf; }
	for mode in 0644 0640 0600; do
		chown root:games /etc/pacman.real.conf
		chmod $mode /etc/pacman.real.conf
		before=$(config_state)
		publication foreign
		forget
		refused "pacman.conf is a link, $mode: installation that fails" as_admin
		[ "$(config_state)" = "$before" ] && ! trusted && pass "  pacman.conf is as before" || { config_state >/tmp/log; fail "  pacman.conf is as before"; }
		publication 1
		forget
		inode=$(stat -L -c %i /etc/pacman.conf)
		check "pacman.conf is a link, $mode: installation" as_admin --no-web
		[ "$(stat -L -c %i /etc/pacman.conf)" = "$inode" ] && [ "$(head -n -2 /etc/pacman.conf | sha256sum)" = "$(tail -n 1 <<<"$before")" ] &&
			grep -qx 'Include = /etc/pacman.d/wallarium.conf' /etc/pacman.conf && pass "  only the line was added" || { config_state >/tmp/log; fail "  only the line was added"; }
		check "pacman.conf is a link, $mode: --remove" as_admin --remove
		[ "$(config_state)" = "$before" ] && none && ! trusted && [ ! -e /etc/pacman.d/wallarium.conf ] && pass "  pacman.conf is as before" || { config_state >/tmp/log; fail "  pacman.conf is as before"; }
		# The next check starts from a good file, whatever this one left.
		rm -f /etc/pacman.conf
		cp /etc/pacman.conf.check /etc/pacman.real.conf
		chmod 0644 /etc/pacman.real.conf
		ln -s pacman.real.conf /etc/pacman.conf
	done

	# Packages from the recipes, which those of the repository replace.
	recipe() {
		mkdir -p "/tmp/recipe/usr/share/$1"
		printf 'pkgname = %s\npkgver = %s\npkgdesc = x\nbuilddate = 1\nsize = 1\narch = x86_64\n' "$1" "$2" >/tmp/recipe/.PKGINFO
		bsdtar -C /tmp/recipe -czf "/tmp/$1.pkg.tar.gz" .PKGINFO usr
		rm -r /tmp/recipe
		pacman -U --noconfirm "/tmp/$1.pkg.tar.gz" >/dev/null 2>&1
	}
	recipe wallarium-bin 0.1.0-1
	recipe wallarium-cef158-bin 158.0.7-1
	check "from the recipes to the repository with --no-web" as_admin --no-web
	[ -n "$(version wallarium)" ] && ! pacman -Qq | grep -q 'wallarium-' && pass "  only the program is there" || fail "  only the program is there"
	check "  --remove" as_admin --remove
fi

# Without root and without sudo the archive is chosen; the container has no session to install it in.
useradd -m someone 2>/dev/null
setpriv --reuid someone --regid someone --clear-groups env HOME=/home/someone sh -c "cat /tmp/install.sh | sh" >/tmp/log 2>&1 </dev/null
grep -q "need root" /tmp/log && grep -q "will be installed into your home directory" /tmp/log && pass "without root: the archive" || fail "without root: the archive"
[ -z "$(find /home/someone/.cache -mindepth 1 2>/dev/null)" ] && pass "  no temporary files left" || fail "  no temporary files left"
exit $failed
