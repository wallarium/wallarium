#!/bin/bash
# Runs as root in a container whose first process is systemd, started by run.sh: what needs a user with a
# session. The copy in the home directory, the change from it to the packages, and the service that
# updates restart. Prints one line "PASS|FAIL name" per check.
export LC_ALL=C.UTF-8 DEBIAN_FRONTEND=noninteractive
SCRIPT=https://wallarium.github.io/wallarium/install.sh
failed=0
. /etc/os-release
echo "### $PRETTY_NAME, with systemd"
pass() { echo "PASS $1"; }
fail() { echo "FAIL $1"; tail -n 25 /tmp/log | sed 's/^/     | /'; failed=1; }
check() { if "${@:2}" >/tmp/log 2>&1 </dev/null; then pass "$1"; else fail "$1"; fi; }
publication() { curl -fsSL "https://wallarium.github.io/select/$1" >/dev/null; }

# Not before the end of the boot: it changes /tmp too.
systemctl is-system-running --wait >/dev/null 2>&1
if command -v apt-get >/dev/null; then
	cp /check/ca.pem /usr/local/share/ca-certificates/check.crt && update-ca-certificates >/dev/null 2>&1
	update() { apt-get update && apt-get upgrade -y; }
elif command -v dnf >/dev/null; then
	cp /check/ca.pem /etc/pki/ca-trust/source/anchors/ && update-ca-trust
	update() { dnf -y --refresh upgrade 'wallarium*'; }
else
	trust anchor --store /check/ca.pem
	update() { pacman -Syu --noconfirm; }
fi
uid=$(id -u user)
for _ in $(seq 30); do [ -S "/run/user/$uid/systemd/private" ] && break; sleep 1; done
as_user() { runuser -u user -- env -i HOME=/home/user USER=user PATH=/home/user/.local/bin:/usr/local/bin:/usr/bin:/bin XDG_RUNTIME_DIR="/run/user/$uid" "$@"; }
# An update of systemd itself starts the manager of the user again.
unit() {
	local value
	for _ in $(seq 10); do value=$(as_user systemctl --user show -P "$1" wallarium.service 2>/dev/null) && break; sleep 1; done
	echo "$value"
}
script() { as_user sh -c "curl -fsSL $SCRIPT | sh -s -- $*"; }

publication 1
check "--home" script --home --no-web
[ -n "$(compgen -G "/home/user/.local/opt/wallarium/releases/*/bin/wallarium")" ] && [ "$(unit FragmentPath)" = /home/user/.config/systemd/user/wallarium.service ] &&
	pass "  the archive is installed for the user" || fail "  the archive is installed for the user"
check "the same command again" script --home
as_user mkdir -p /home/user/.config/niri /home/user/.config/wallarium /home/user/dotfiles /home/user/.local/state/wallarium
echo 'spawn-at-startup "/home/user/.local/bin/wallarium-session" "start"' | as_user tee /home/user/.config/niri/config.kdl >/dev/null
echo keep | as_user tee /home/user/.local/state/wallarium/chosen >/dev/null
# The settings are a file of the user, here a link into their dotfiles.
echo '# mine' | as_user tee /home/user/dotfiles/config.toml >/dev/null
as_user ln -s /home/user/dotfiles/config.toml /home/user/.config/wallarium/config.toml
settings() { [ -L /home/user/.config/wallarium/config.toml ] && [ "$(cat /home/user/.config/wallarium/config.toml)" = '# mine' ]; }

check "from the archive to the packages" script
grep -q 'remove the copy of Wallarium' /tmp/log && pass "  announced" || fail "  announced"
[ ! -e /home/user/.local/opt/wallarium ] && [ ! -e /home/user/.config/systemd/user/wallarium.service ] &&
	[ ! -e /home/user/.local/share/wallarium/install.json ] && pass "  no second copy" || fail "  no second copy"
[ "$(cat /home/user/.local/state/wallarium/chosen)" = keep ] && pass "  what the service remembers stays" || fail "  what the service remembers stays"
settings && pass "  the settings stay" || fail "  the settings stay"
[ "$(readlink /home/user/.local/bin/wallarium-session)" = /usr/bin/wallarium-session ] && pass "  the path in the autostart still works" ||
	fail "  the path in the autostart still works"
[ "$(unit FragmentPath)" = /usr/lib/systemd/user/wallarium.service ] && pass "  the service is that of the package" || fail "  the service is that of the package"
check "--home is refused next to the packages" bash -c "! runuser -u user -- sh -c 'curl -fsSL $SCRIPT | sh -s -- --home'"

# There is no compositor here, so the real engine cannot run; what counts is who restarts the unit.
as_user mkdir -p /home/user/.config/systemd/user/wallarium.service.d
as_program() {
	printf '[Unit]\nConditionEnvironment=\n[Service]\nType=simple\nRestart=no\nExecStart=\nExecStart=%s\nExecStop=\n' "$1" |
		as_user tee /home/user/.config/systemd/user/wallarium.service.d/check.conf >/dev/null
	as_user systemctl --user daemon-reload
}
# systemd keeps the unit of a failed service in memory, and would start the old one next time.
as_program /usr/bin/false
as_user systemctl --user start wallarium.service
for _ in $(seq 10); do [ "$(unit ActiveState)" = failed ] && break; sleep 1; done
publication 2
check "update with the service failed" update
[ "$(unit ActiveState)" = failed ] && [ "$(unit NeedDaemonReload)" = no ] && pass "  it stays stopped, with the new unit" ||
	fail "  it stays stopped, with the new unit"
as_program "/usr/bin/sleep infinity"
check "  removal" script --remove
publication 1
rm -f /var/lib/apt/lists/wallarium*
check "installation" script
as_user systemctl --user start wallarium.service
before=$(unit MainPID)
publication 2
check "update with the service running" update
sed -n '/allarium/p' /tmp/log | tail -n 4 | sed 's/^/     > /' | cut -c1-160
# The restart does not hold up the update.
for _ in $(seq 20); do after=$(unit MainPID); [ "$after" != "$before" ] && [ "$after" != 0 ] && break; sleep 1; done
[ "$(unit ActiveState)" = active ] && [ "$before" != "$after" ] && pass "  it was restarted" || fail "  it was restarted"
# A service that is still starting has the old engine too.
starting() {
	as_user systemctl --user stop wallarium.service
	as_user systemctl --user start --no-block wallarium.service
	for _ in $(seq 20); do [ "$(unit ActiveState)" = activating ] && break; sleep 0.2; done
	started=$(unit InvocationID)
	[ "$(unit ActiveState)" = activating ]
}
printf '[Service]\nExecStartPre=/usr/bin/sleep 8\n' | as_user tee /home/user/.config/systemd/user/wallarium.service.d/slow.conf >/dev/null
as_user systemctl --user daemon-reload
starting && check "restart while the service starts" /usr/lib/wallarium/running-services restart || fail "restart while the service starts"
for _ in $(seq 25); do [ "$(unit ActiveState)" = active ] && break; sleep 1; done
[ "$(unit ActiveState)" = active ] && [ "$(unit InvocationID)" != "$started" ] && pass "  it started anew" || fail "  it started anew"
starting && check "stop while the service starts" /usr/lib/wallarium/running-services stop || fail "stop while the service starts"
# To systemd a start that was cut short has failed.
[[ "$(unit ActiveState)" =~ ^(inactive|failed)$ ]] && pass "  it does not come up" || fail "  it does not come up"
as_user rm /home/user/.config/systemd/user/wallarium.service.d/slow.conf
as_user systemctl --user daemon-reload
as_user systemctl --user start wallarium.service
after=$(unit MainPID)
# A user whose systemd accepts calls and never answers them: the update of the system does not wait for it, the
# others are served, and the program that runs as that user has no way to the terminal of root.
useradd -m silent
before=$after
check "restart with a user who does not answer" timeout 100 python3 /scripts/silent.py "$(id -u silent)"
sed 's/^/     > /' /tmp/log
for _ in $(seq 20); do after=$(unit MainPID); [ "$after" != "$before" ] && [ "$after" != 0 ] && break; sleep 1; done
[ "$(unit ActiveState)" = active ] && [ "$before" != "$after" ] && pass "  the service of the other user was restarted" || fail "  the service of the other user was restarted"
check "removal with the service running" script --remove
[ "$(unit ActiveState)" = inactive ] && pass "  it was stopped" || fail "  it was stopped"
settings && pass "  the settings stay" || fail "  the settings stay"
exit $failed
