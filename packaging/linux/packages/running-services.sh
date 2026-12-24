#!/bin/sh
# Installed as /usr/lib/wallarium/running-services; the scripts of the package run it as root:
#   running-services restart   after an update: the engine of a running service is the old one, and the
#                              programs it starts are already the new ones
#   running-services stop      before the package is removed
# Only a service that runs from the package is touched: nothing is started where it was not running,
# and a copy in a home directory has a unit of its own.
#
# The other end of each socket belongs to a user, and the update of the whole system waits here. So every
# call has a time limit, users do not wait for each other, and what runs as a user has neither the terminal
# nor the environment of root.
set -u

UNIT=wallarium.service
case ${1:-} in
restart | stop) action=$1 ;;
*) echo "usage: running-services restart|stop" >&2; exit 2 ;;
esac
[ -d /run/systemd/system ] || exit 0
cd /

# SECONDS ARGUMENTS...: systemctl --user as the user $uid.
user_systemctl() {
	limit=$1
	shift
	timeout -k 2 "$limit" setsid env -i PATH=/usr/bin:/bin XDG_RUNTIME_DIR="$runtime" \
		setpriv --reuid "$uid" --regid "$gid" --init-groups systemctl --user "$@" </dev/null 2>/dev/null
}

# The service of the user whose runtime directory is $runtime.
handle() {
	uid=${runtime##*/}
	gid=$(id -g "$uid" 2>/dev/null) || return 0
	name=$(id -un "$uid")
	# The same update may have replaced systemd: its user managers refuse calls while they start again.
	end=$(($(date +%s) + 10))
	until unit=$(user_systemctl 10 show --property FragmentPath --value "$UNIT"); do
		if [ "$(date +%s)" -ge "$end" ]; then
			echo "wallarium: systemd of user $name does not answer; the wallpaper service was left as it is" >&2
			return 1
		fi
		sleep 1
	done
	[ "$unit" = "/usr/lib/systemd/user/$UNIT" ] || return 0
	# Also where the service does not run: systemd keeps the old unit of one that has failed.
	[ "$action" = stop ] || user_systemctl 10 daemon-reload >/dev/null
	# Neither starts a service that does not run, and both reach one that is still starting.
	if [ "$action" = stop ]; then
		# The files go next, so this waits; the unit has TimeoutStopSec=30.
		user_systemctl 40 stop "$UNIT" >/dev/null && return 0
	else
		user_systemctl 5 --no-block try-restart "$UNIT" >/dev/null && return 0
	fi
	echo "wallarium: cannot $action the wallpaper service of user $name; see: systemctl --user status $UNIT" >&2
	return 1
}

jobs=''
for runtime in /run/user/*; do
	[ -S "$runtime/systemd/private" ] || continue
	handle &
	jobs="$jobs $!"
done
failed=0
for job in $jobs; do wait "$job" || failed=1; done
exit "$failed"
