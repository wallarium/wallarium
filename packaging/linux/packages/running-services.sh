#!/bin/sh
# Installed as /usr/lib/wallarium/running-services; the scripts of the package run it as root:
#   running-services restart   after an update: the engine of a running service is the old one, and the
#                              programs it starts are already the new ones
#   running-services stop      before the package is removed
# Only a service that runs from the package is touched: nothing is started where it was not running,
# and a copy in a home directory has a unit of its own.
set -u

UNIT=wallarium.service
case ${1:-} in
restart) action=try-restart ;;
stop) action=stop ;;
*) echo "usage: running-services restart|stop" >&2; exit 2 ;;
esac
[ -d /run/systemd/system ] || exit 0

failed=0
for runtime in /run/user/*; do
	[ -S "$runtime/systemd/private" ] || continue
	uid=${runtime##*/}
	gid=$(id -g "$uid") || continue
	user_systemctl() {
		timeout 90 setpriv --reuid "$uid" --regid "$gid" --init-groups \
			env XDG_RUNTIME_DIR="$runtime" systemctl --user "$@"
	}
	# The same update may have replaced systemd: its user managers do not answer while they start again.
	attempt=1
	until unit=$(user_systemctl show --property FragmentPath --value "$UNIT" 2>/dev/null) || [ "$attempt" = 10 ]; do
		attempt=$((attempt + 1))
		sleep 1
	done
	[ "$unit" = "/usr/lib/systemd/user/$UNIT" ] || continue
	user_systemctl is-active --quiet "$UNIT" || continue
	[ "$1" = stop ] || user_systemctl daemon-reload
	if ! user_systemctl "$action" "$UNIT"; then
		echo "wallarium: cannot $1 the wallpaper service of user $(id -un "$uid"); see: systemctl --user status $UNIT" >&2
		failed=1
	fi
done
exit "$failed"
