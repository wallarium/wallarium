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
	apt-get install -y -q ca-certificates sudo gpg wget $tool >/dev/null 2>&1
	cp /check/ca.pem /usr/local/share/ca-certificates/check.crt && update-ca-certificates >/dev/null 2>&1
	version() { dpkg-query -W -f '${db:Status-Status} ${Version}' "$1" 2>/dev/null | sed -n 's/^installed //p'; }
	update() { apt-get update && apt-get upgrade -y; }
	forget() { apt-get clean; rm -f /var/lib/apt/lists/wallarium*; }
	config=/etc/apt/sources.list.d
elif command -v dnf >/dev/null; then
	# The mirror list of Fedora may be out of reach.
	[ -z "${MIRROR:-}" ] || {
		sed -i 's|^enabled=1|enabled=0|' /etc/yum.repos.d/fedora-cisco*.repo
		sed -i -e 's|^metalink=|#&|' -e "s|^#baseurl=http://download.example/pub/fedora/linux|baseurl=$MIRROR|" \
			/etc/yum.repos.d/fedora{,-updates}.repo
	}
	cp /check/ca.pem /etc/pki/ca-trust/source/anchors/ && update-ca-trust
	dnf -y install util-linux util-linux-script sudo gnupg2 >/dev/null 2>&1
	version() { rpm -q --qf '%{VERSION}-%{RELEASE}' "$1" 2>/dev/null | grep -v 'not installed'; }
	update() { dnf -y --refresh upgrade 'wallarium*'; }
	forget() { rm -rf /var/cache/libdnf5/wallarium-*; }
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
# The versions of the two releases, as 0.1.0-1.
mapfile -t -O 1 release </check/versions
all_at() { local name; for name in wallarium wallarium-web; do [ "$(version $name)" = "${release[$1]}" ] || { echo "$name $(version $name)"; return 1; }; done; }
none() { [ -z "$(version wallarium)$(version wallarium-web)$(version wallarium-cef158)" ]; }

useradd -m admin
mkdir -p /etc/sudoers.d
echo 'admin ALL=(ALL) NOPASSWD: ALL' >/etc/sudoers.d/check

# The key $1, or the first one of the repository, is among those the package manager trusts.
trusted() {
	local fingerprint=${1:-$fingerprint}
	if command -v pacman >/dev/null; then
		pacman-key --list-keys "$fingerprint" >/dev/null 2>&1
	elif command -v rpm >/dev/null; then
		# In the files dnf takes keys from when it needs them, or already taken.
		for key in /etc/pki/rpm-gpg/RPM-GPG-KEY-wallarium*; do
			[ ! -e "$key" ] || ! gpg --batch --with-colons --show-keys "$key" 2>/dev/null | grep -q ":$fingerprint:" || return 0
		done
		for key in $(rpm -qa --qf '%{VERSION}\n' 'gpg-pubkey*'); do [[ $fingerprint = *"${key^^}" ]] && return 0; done
		return 1
	else
		gpg --batch --with-colons --show-keys /usr/share/keyrings/wallarium.asc 2>/dev/null | grep -q ":$fingerprint:"
	fi
}
# No package, no repository, no key.
untouched() { none && [ "$(snapshot)" = "$clean" ] && ! trusted; }

publication 1
clean=$(snapshot)
get "$SCRIPT" >/tmp/install.sh
next=$(cat /check/next.fingerprint)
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
publication repository
refused "first installation: changed wallarium-repository" script
grep -q "it was not used" /tmp/log && untouched && pass "  not used" || fail "  not used"
publication packages
forget >/dev/null 2>&1
# dnf trusts the key as soon as it has a good file; an installation can still fail after that.
if command -v rpmkeys >/dev/null && command -v dnf >/dev/null; then
	rpmkeys --import /check/key.asc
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
/usr/bin/ffmpeg -version >/tmp/log 2>&1 && pass "  the packages that came along stay" || fail "  the packages that came along stay"
trusted && fail "  the key is not trusted any more" || pass "  the key is not trusted any more"
check "--remove again" script --remove

# As a user with sudo, where pacman.conf is a link to a file that only root and a group may read.
if [ -e /etc/pacman.conf ]; then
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
		[ "$(stat -L -c %i /etc/pacman.conf)" = "$inode" ] && [ "$(head -n -1 /etc/pacman.conf | sha256sum)" = "$(tail -n 1 <<<"$before")" ] &&
			grep -qxF 'Include = /etc/pacman.d/wallarium.conf' /etc/pacman.conf && pass "  only the line was added" || { config_state >/tmp/log; fail "  only the line was added"; }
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
	[ -n "$(version wallarium)" ] && [ -z "$(pacman -Qq | grep 'wallarium-' | grep -v repository)" ] && pass "  only the program is there" || fail "  only the program is there"
	check "  --remove" as_admin --remove
fi

# A full disk. The script may stop at any step; the package manager has to work after it, and a second
# attempt with enough space has to finish the job.
case $config in
*pacman*)
	parts="/etc/pacman.conf /etc/pacman.d/gnupg"
	source=/etc/pacman.d/wallarium.conf
	named() { grep -qxF 'Include = /etc/pacman.d/wallarium.conf' /etc/pacman.conf; }
	complete() { [ -s $source ] && { trusted || trusted "$next"; }; }
	refresh() { pacman -Sy; }
	remove_by_hand() { pacman -R --noconfirm "$1"; }
	;;
*yum*)
	parts="/etc/yum.repos.d /etc/pki/rpm-gpg"
	named() { [ -e /etc/yum.repos.d/wallarium.repo ]; }
	complete() { grep -q '^gpgkey' /etc/yum.repos.d/wallarium.repo && grep -q 'END PGP' /etc/pki/rpm-gpg/RPM-GPG-KEY-wallarium; }
	source=/etc/yum.repos.d/wallarium.repo
	# shellcheck disable=SC2046
	refresh() { dnf -y $(! named || echo --setopt=wallarium.skip_if_unavailable=False) makecache; }
	remove_by_hand() { dnf -y remove "$1"; }
	;;
*)
	parts=/etc/apt/sources.list.d
	named() { [ -e /etc/apt/sources.list.d/wallarium.sources ]; }
	complete() { grep -q '^Signed-By' /etc/apt/sources.list.d/wallarium.sources && grep -q 'END PGP' /usr/share/keyrings/wallarium.asc; }
	source=/etc/apt/sources.list.d/wallarium.sources
	refresh() { apt-get update; }
	remove_by_hand() { apt-get remove -y "$1"; }
	;;
esac
# DIRECTORY KIB: fills its file system and leaves so much free.
fill() {
	[ "$2" = 0 ] || dd if=/dev/zero of="$1/reserve" bs=1K count="$2" status=none
	dd if=/dev/zero of="$1/filler" bs=1K status=none 2>/dev/null
	rm -f "$1/reserve"
}
release() { rm -f /full-tmp/filler /full-etc/filler; }
works() { { ! named || complete; } && forget >/dev/null 2>&1 && refresh; }
gone() { none && ! named && ! trusted && ! trusted "$next" && [ -z "$(version wallarium-repository)" ]; }
# NAME: after an attempt that ended with $status, on the disk that is still full.
after_attempt() {
	cp /tmp/log /tmp/attempt
	check "$1: the package manager works" works
	[ "$status" = 0 ] || grep -q "Wallarium is removed\|Wallarium is installed" /tmp/attempt && said=1 || said=0
	if [ "$status" = 0 ] || [ "$said" = 0 ]; then pass "  the script says how it ended"; else cp /tmp/attempt /tmp/log; fail "  the script says how it ended"; fi
	if [ "$status" = 0 ] && [ "$2" = remove ]; then gone && pass "  removed" || { cp /tmp/attempt /tmp/log; fail "  removed"; }; fi
	if [ "$status" != 0 ] && [ "$2" = install ] && none; then ! named && pass "  no repository left" || { cp /tmp/attempt /tmp/log; fail "  no repository left"; }; fi
	release
	check "  --remove with enough space" script --remove
	gone && pass "  nothing left" || fail "  nothing left"
}
attempt() { get "$SCRIPT" | TMPDIR=$1 sh -s -- "${@:2}" >/tmp/log 2>&1; status=$?; }
publication 1
forget >/dev/null 2>&1
check "installation before the disk is full" script --no-web
fill /full-tmp 0
attempt /full-tmp --remove
after_attempt "--remove with a full TMPDIR" remove
fill /full-tmp 0
attempt /full-tmp --no-web
after_attempt "installation with a full TMPDIR" install

# The next checks start from a good file, whatever the last ones left.
[ ! -e /etc/pacman.conf.check ] || cat /etc/pacman.conf.check >/etc/pacman.conf
for part in $parts; do
	cp -a -L "$part" /full-etc/
	mv "$part" "$part.before"
	ln -s "/full-etc/$(basename "$part")" "$part"
done
check "installation before /etc is full" script --no-web
fill /full-etc 0
attempt /tmp --remove
after_attempt "--remove with a full /etc" remove
if [ -d /etc/pacman.d/gnupg ]; then
	# The keys on another disk: they could be deleted while pacman.conf cannot be changed.
	rm /etc/pacman.d/gnupg
	mv /etc/pacman.d/gnupg.before /etc/pacman.d/gnupg
	check "installation before /etc is full, keys elsewhere" script --no-web
	fill /full-etc 0
	attempt /tmp --remove
	after_attempt "--remove with a full /etc, keys elsewhere" remove
	mv /etc/pacman.d/gnupg /etc/pacman.d/gnupg.before
	rm -rf /full-etc/gnupg
	cp -a /etc/pacman.d/gnupg.before /full-etc/gnupg
	ln -s /full-etc/gnupg /etc/pacman.d/gnupg
fi
for free in 0 4 8 12 24 48 100; do
	fill /full-etc $free
	attempt /tmp --no-web
	after_attempt "installation with $free KiB free in /etc" install
done
for part in $parts; do
	rm "$part"
	mv "$part.before" "$part"
done

# A failure at every step in turn: a sudo that refuses the call number $at, or every call from that one on.
mkdir -p /tmp/fault
cat >/tmp/fault/sudo <<'EOF'
#!/bin/sh
count=$(($(cat /tmp/fault/count) + 1))
echo "$count" >/tmp/fault/count
[ "$count" "$(cat /tmp/fault/how)" "$(cat /tmp/fault/at)" ] || exec /usr/bin/sudo "$@"
echo "refused: $*" | head -n 1 >&2
exit 1
EOF
chmod 0755 /tmp/fault/sudo
touch /tmp/fault/count
chown admin /tmp/fault/count
for how in -eq -ge; do
	[ $how = -eq ] && kind="one refused step" || kind="everything refused from one step on"
	for action in --no-web --remove; do
		bad=''
		# The first call only asks whether sudo works.
		for at in $(seq 2 40); do
			echo $how >/tmp/fault/how
			echo "$at" >/tmp/fault/at
			echo 0 >/tmp/fault/count
			runuser -u admin -- env -i HOME=/home/admin PATH=/tmp/fault:/usr/bin:/usr/sbin sh /tmp/install.sh $action >/tmp/attempt 2>&1 </dev/null
			status=$?
			works >/tmp/log 2>&1 || bad="$bad $at"
			if [ $status = 0 ]; then
				if [ $action = --remove ]; then gone || bad="$bad $at(left)"; fi
				[ "$(cat /tmp/fault/count)" -ge "$at" ] || break
			elif [ $how$action = -eq--no-web ] && none && { named || trusted; }; then
				bad="$bad $at(left)"
			fi
			[ -z "$bad" ] || { cat /tmp/attempt >>/tmp/log; break; }
			# The next one starts from the same state.
			if [ $action = --remove ]; then script --no-web; else script --remove; fi >/tmp/log 2>&1 </dev/null || { bad="$bad $at(again)"; break; }
		done
		if [ -z "$bad" ] && [ "$at" -gt 4 ] && [ "$at" -lt 40 ]; then
			pass "$action, $kind: the package manager works after each ($((at - 2)))"
		else
			fail "$action, $kind: step$bad of $at"
		fi
		[ $action = --no-web ] && check "  installation" script --no-web
	done
	check "  --remove" script --remove
done

# The way to another key and another address, by ordinary updates only.
publication 1
forget >/dev/null 2>&1
check "installation before the change of the key" script --no-web
step() { publication "$1"; update >/tmp/log 2>&1 </dev/null; }
is() { [[ $(version "$1") = *"$2" ]]; }
step both && is wallarium-repository 2-1 && trusted && trusted "$next" && pass "update: both keys are trusted" || fail "update: both keys are trusted"
step taken-over && is wallarium-repository 3-1 && is wallarium "${release[2]}" && pass "update: the new key signs" || fail "update: the new key signs"
step moved && is wallarium-repository 4-1 && grep -q new.wallarium.test $source && pass "update: another address" || fail "update: another address"
# rpm keeps a key until somebody removes it; dnf does not use it for lists any more.
[ "$config" = /etc/yum.repos.d ] || { trusted && fail "  the old key is not trusted any more" || pass "  the old key is not trusted any more"; }
publication moved+moved
check "  the new address works without the old one" works
publication moved
check "--remove" script --remove
gone && pass "  nothing left" || fail "  nothing left"

publication 1
forget >/dev/null 2>&1
check "installation before a change of the key that is missed" script --no-web
step taken-over
is wallarium "${release[1]}" && pass "update refused: only the unknown new key signs" || fail "update refused: only the unknown new key signs"
check "  the same command again" script
is wallarium "${release[2]}" && is wallarium-repository 3-1 && trusted "$next" && pass "  brings the new key and the update" || fail "  brings the new key and the update"
check "--remove" script --remove
gone && pass "  nothing left" || fail "  nothing left"

# A source that the user changed.
publication 1
forget >/dev/null 2>&1
check "installation before the user changes the source" script --no-web
echo '# mine' >>$source
step both && step taken-over && step moved && is wallarium-repository 4-1 && tail -n 1 $source | grep -qx '# mine' && ls $source.* >/tmp/log 2>&1 &&
	pass "update: the changed source stays, the new one lies next to it" || fail "update: the changed source stays, the new one lies next to it"
check "  the package manager works" works
[ -z "${tool:-}" ] || [ -z "$(dpkg --audit)" ] && pass "  no package waits for an answer" || fail "  no package waits for an answer"
check "  the same command again" script
tail -n 1 $source | grep -qx '# mine' && pass "  it stays" || fail "  it stays"
rm $source
check "the same command after the source was deleted" script
[ -s $source ] && works >/tmp/log 2>&1 && pass "  it is back" || fail "  it is back"

# An old copy of the script in a system that knows the new address and the new key.
refused "an old copy of the script" sh /tmp/install.sh
grep -q "Download it again" /tmp/log && pass "  it says what to do" || fail "  it says what to do"
works >/tmp/log 2>&1 && pass "  the package manager works" || fail "  the package manager works"
check "--remove with an old copy of the script" sh /tmp/install.sh --remove
gone && pass "  nothing left" || fail "  nothing left"

# Whatever is missing or was interrupted, the same command brings back.
good() { is wallarium-repository "$1-1" && named && complete && works; }
publication 2
forget >/dev/null 2>&1
check "installation before the damage" script --no-web
if [ -d /etc/pacman.d/gnupg ]; then
	# The usual way to repair the keyring of pacman.
	rm -rf /etc/pacman.d/gnupg
	{ pacman-key --init && pacman-key --populate archlinux; } >/dev/null 2>&1
elif command -v rpm >/dev/null && command -v dnf >/dev/null; then
	rm -f /etc/pki/rpm-gpg/RPM-GPG-KEY-wallarium*
else
	rm -f /usr/share/keyrings/wallarium.asc
fi
check "the same command after the key was lost" script
check "  repaired" good 1
check "--remove after that" script --remove
gone && pass "  nothing left" || fail "  nothing left"

check "installation before the record of the package is lost" script --no-web
if [ -d /etc/pacman.d/gnupg ]; then
	rm -rf /var/lib/pacman/local/wallarium-*
elif command -v dnf >/dev/null; then
	rpm -e --justdb --nodeps --noscripts wallarium-repository wallarium
else
	# Unpacked and not configured, with a source that the user changed.
	echo '# mine' >>$source
	get https://github.com/wallarium/wallarium/releases/download/packages/wallarium_${release[2]}_amd64.deb >/tmp/w.deb
	publication moved
	get https://wallarium.github.io/wallarium/wallarium-repository.deb >/tmp/r.deb
	interrupt() { dpkg --unpack /tmp/r.deb /tmp/w.deb >/dev/null 2>&1; [ -n "$(dpkg --audit)" ]; }
	check "  interrupted" interrupt
fi
publication moved
check "the same command after an interrupted installation" script --no-web
check "  repaired" good 4
[ -z "${tool:-}" ] || check "  interrupted again" interrupt
check "--remove after an interrupted installation" script --remove
gone && pass "  nothing left" || fail "  nothing left"
[ -z "${tool:-}" ] || [ -z "$(dpkg --audit)" ] && pass "  no package is left half-way" || fail "  no package is left half-way"
publication 2
forget >/dev/null 2>&1

# The source without its package.
echo '# nobody knows where from' >$source
check "--remove of a source without its package" script --remove
[ ! -e $source ] && pass "  it is gone" || fail "  it is gone"

if [ -n "${tool:-}" ]; then
	check "installation before an update is interrupted" script --no-web
	dpkg --unpack /tmp/r.deb >/dev/null 2>&1
	dpkg --purge wallarium-repository >/tmp/log 2>&1
	[ -z "$(ls $source* 2>/dev/null)" ] && pass "purge of the interrupted update takes the source along" || fail "purge of the interrupted update takes the source along"
	check "  --remove" script --remove

	# Another package waits for an answer about a file that the user changed. Nobody but the user gives it.
	for number in 1 2; do
		mkdir -p /tmp/other/DEBIAN /tmp/other/etc
		printf 'Package: other\nVersion: %s\nArchitecture: all\nMaintainer: x <x@localhost>\nDescription: x\n' $number >/tmp/other/DEBIAN/control
		echo /etc/other.conf >/tmp/other/DEBIAN/conffiles
		echo "version $number" >/tmp/other/etc/other.conf
		dpkg-deb --build /tmp/other /tmp/other-$number.deb >/dev/null
	done
	other_waits() { [ "$(dpkg-query -W -f '${db:Status-Status}' other)" = unpacked ] && [ "$(cat /etc/other.conf)" = mine ] && [ ! -e /etc/other.conf.dpkg-dist ]; }
	says() { grep -q "sudo dpkg --configure -a" /tmp/log; }
	dpkg -i /tmp/other-1.deb >/dev/null
	echo mine >/etc/other.conf
	dpkg --unpack /tmp/other-2.deb >/dev/null
	refused "installation while another package is interrupted" script --no-web
	says && other_waits && gone && pass "  nothing was changed" || fail "  nothing was changed"
	dpkg --force-confold --configure -a >/dev/null 2>&1
	check "installation after that" script --no-web
	dpkg -i /tmp/other-1.deb >/dev/null 2>&1 </dev/null
	dpkg --force-confold --configure -a >/dev/null 2>&1
	echo mine >/etc/other.conf
	rm -f /etc/other.conf.dpkg-*
	dpkg --unpack /tmp/other-2.deb /tmp/r.deb >/dev/null 2>&1
	refused "--remove while another package is interrupted" script --remove
	says && other_waits && [ -n "$(version wallarium)" ] && [ -s $source ] && pass "  nothing was changed but the own package finished" || fail "  nothing was changed but the own package finished"
	dpkg --purge --force-all other >/dev/null 2>&1
	check "--remove after that" script --remove
	gone && pass "  nothing left" || fail "  nothing left"
fi

# With somebody at the terminal, who agrees to everything.
get "$SCRIPT" >/tmp/install-now.sh
check "installation on a terminal" sh -c 'while sleep 3; do echo y; done | script -qec "sh /tmp/install-now.sh --no-web" /dev/null'
is wallarium-repository 1-1 && [ -n "$(version wallarium)" ] && complete && pass "  installed" || fail "  installed"
check "  --remove" script --remove

# As the guide says.
by_hand() {
	awk -v family="$1" '
		/^## Adding the repository by hand/ { part = 1 }
		/^## What the packages do/ { part = 0 }
		part && /^\*\*/ { mine = index($0, family) }
		/^```/ { code = !code && /sh/; next }
		part && mine && code && /wallarium-repository/' /check/install.md >/tmp/by-hand
	cat /tmp/by-hand
	[ -s /tmp/by-hand ] && (cd /tmp && yes | sh -e /tmp/by-hand)
}
case $config in *pacman*) guide=Arch ;; *yum*) guide=Fedora ;; *) guide=Ubuntu ;; esac
check "wallarium-repository by hand, as in the guide" by_hand $guide
is wallarium-repository 1-1 && complete && pass "  it is there" || fail "  it is there"
check "the same command after that" script --no-web
check "  the package manager works" works

# Without the script.
check "wallarium-repository removed with the package manager" remove_by_hand wallarium-repository
check "  the package manager works" works
check "--remove" script --remove
gone && pass "  nothing left" || fail "  nothing left"

# The files in /etc that the user should not change, but may have. No update asks about them, and no change is lost.
autostart=/etc/xdg/autostart/wallarium.desktop
other() { tail -n 1 "$1" 2>/dev/null | grep -qx '# another version'; }
mine() { tail -n 1 "$1" 2>/dev/null | grep -qx '# mine'; }
publication 2
forget >/dev/null 2>&1
check "installation before other files in /etc" script --no-web
if [ -n "${tool:-}" ]; then
	profile=/etc/apparmor.d/wallarium
	# NAME VERSION: the published package under another version, unpacked for changes.
	get https://github.com/wallarium/wallarium/releases/download/packages/wallarium_${release[2]}_amd64.deb >/tmp/same.deb
	variant() {
		rm -rf "/tmp/$1"
		dpkg-deb -R /tmp/same.deb "/tmp/$1"
		sed -i "s/^Version:.*/Version: $2/" "/tmp/$1/DEBIAN/control"
	}
	pack() { dpkg-deb -Znone --root-owner-group -b "/tmp/$1" "/tmp/$1.deb" >/dev/null; }
	variant next "${release[2]%-*}-99"
	for file in $autostart $profile; do echo '# another version' >>/tmp/next/usr/share/wallarium$file; done
	pack next
	# As 0.1.0 was: the files are conffiles, and no script knows of them.
	variant first 0.1.0-0
	mv /tmp/first/usr/share/wallarium/etc /tmp/first/etc
	printf '%s\n' $profile $autostart >/tmp/first/DEBIAN/conffiles
	rm -f /tmp/first/DEBIAN/preinst /tmp/first/DEBIAN/postinst /tmp/first/DEBIAN/postrm
	pack first
	install_deb() { dpkg -i "/tmp/$1.deb"; }
	fresh() { dpkg --purge wallarium && install_deb first; }
	forgotten() { ! dpkg-query -W -f '${Conffiles}' wallarium | grep -q /etc/; }
	both() { "$1" $autostart && "$1" $profile; }
	# Both changed: the autostart of the user stays, and the profile is the new one.
	settled() { mine $autostart && other $autostart.dpkg-dist && other $profile && mine $profile.dpkg-old; }
	nothing_aside() { ! ls $autostart.* $profile.* 2>/dev/null; }
	change() { for file in $autostart $profile; do echo '# mine' >>$file; done; }

	check "0.1.0 with its conffiles" fresh
	check "update from 0.1.0" install_deb next
	both other && nothing_aside && forgotten && pass "  the new files, and dpkg knows of none" || fail "  the new files, and dpkg knows of none"
	check "0.1.0, changed by the user" fresh
	change
	check "update from 0.1.0 with the same files" install_deb same
	both mine && nothing_aside && forgotten && pass "  the changed ones stay" || fail "  the changed ones stay"
	check "update with other files" install_deb next
	settled && grep -q "$autostart.dpkg-dist" /tmp/log && grep -q "$profile.dpkg-old" /tmp/log && pass "  the autostart of the user stays, the profile is new, and the user is told" || fail "  the autostart of the user stays, the profile is new, and the user is told"
	check "0.1.0 over the later version" dpkg --force-confold -i /tmp/first.deb
	check "update from 0.1.0" install_deb same
	forgotten && ! ls /etc/xdg/autostart/*.dpkg-remove /etc/apparmor.d/*.dpkg-remove 2>/dev/null && mine $autostart && pass "  the autostart of the user stays" || fail "  the autostart of the user stays"
	check "0.1.0, changed by the user" fresh
	change
	check "update from 0.1.0 with other files" install_deb next
	settled && forgotten && pass "  the autostart of the user stays, the profile is new" || fail "  the autostart of the user stays, the profile is new"
	check "0.1.0, files deleted by the user" fresh
	rm $autostart $profile
	check "update from 0.1.0" install_deb next
	[ ! -e $autostart ] && [ ! -e $profile ] && pass "  they stay deleted" || fail "  they stay deleted"
	check "removal" dpkg --remove wallarium
	check "installation" install_deb next
	both other && pass "  they are back" || fail "  they are back"
	check "0.1.0, removed but not purged" fresh
	dpkg --remove wallarium >/dev/null 2>&1
	check "installation over it" install_deb next
	both other && nothing_aside && pass "  the new files" || fail "  the new files"
	change
	check "purge" dpkg --purge wallarium
	[ ! -e $autostart ] && [ ! -e $profile ] && nothing_aside && [ ! -e /var/lib/wallarium ] && pass "  no files left" || fail "  no files left"
else
	if command -v dnf >/dev/null; then
		cp /check/other-version.rpm /tmp/next.rpm
		install_next() { rpm -U --nosignature /tmp/next.rpm; }
		kept() { mine $autostart && other $autostart.rpmnew; }
	else
		mkdir /tmp/next
		get https://github.com/wallarium/wallarium/releases/download/packages/wallarium-${release[2]}-x86_64.pkg.tar.zst | bsdtar -xf - -C /tmp/next
		echo '# another version' >>/tmp/next$autostart
		sed -i 's/^pkgver = .*/pkgver = '"${release[2]%-*}"'-99/' /tmp/next/.PKGINFO
		rm /tmp/next/.MTREE
		bsdtar -C /tmp/next -czf /tmp/next.pkg.tar.gz .PKGINFO etc usr
		install_next() { pacman -U --noconfirm /tmp/next.pkg.tar.gz; }
		kept() { mine $autostart && other $autostart.pacnew; }
	fi
	check "update with another file" install_next
	other $autostart && [ -z "$(ls $autostart.* 2>/dev/null)" ] && pass "  the new file" || fail "  the new file"
	script --remove >/dev/null 2>&1 </dev/null
	check "installation" script --no-web
	echo '# mine' >>$autostart
	check "update with another file, changed by the user" install_next
	kept && grep -q "$autostart" /tmp/log && pass "  the changed one is kept, and the user is told" || fail "  the changed one is kept, and the user is told"
fi
script --remove >/dev/null 2>&1 </dev/null
rm -f $autostart.*

# Without root and without sudo the archive is chosen; the container has no session to install it in.
useradd -m someone 2>/dev/null
setpriv --reuid someone --regid someone --clear-groups env HOME=/home/someone sh -c "cat /tmp/install.sh | sh" >/tmp/log 2>&1 </dev/null
grep -q "need root" /tmp/log && grep -q "will be installed into your home directory" /tmp/log && pass "without root: the archive" || fail "without root: the archive"
[ -z "$(find /home/someone/.cache -mindepth 1 2>/dev/null)" ] && pass "  no temporary files left" || fail "  no temporary files left"
exit $failed
