#!/bin/bash
# Remove what packaging/macos/install.sh installed for the current user (README: Удаление).
#
#   packaging/macos/uninstall.sh [--purge]
#
# Stops and removes the LaunchAgent, the binaries in
# ~/Applications/Wallarium, the manager's per-start state under $TMPDIR/wallarium-store and
# install.json (only when it names that engine). User data stays unless --purge is given:
# logs (~/Library/Logs/wallarium), the settings in config.toml and what the manager remembers
# (~/Library/Application Support/wallarium) and caches
# (~/Library/Caches/wallarium). Safe to run again.
#
# Written for the stock /bin/bash 3.2 of macOS and BSD tools.
set -euo pipefail

LABEL=local.wallarium.manager

die() { echo "uninstall.sh: $*" >&2; exit 1; }
note() { echo "uninstall.sh: $*"; }

purge=''
while [ $# -gt 0 ]; do
    case "$1" in
        --purge) purge=1; shift ;;
        -h|--help) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) die "unknown option: $1 (see --help)" ;;
    esac
done

case "${HOME:-}" in
    /?*) HOME=${HOME%/} ;;
    *) die "HOME must be an absolute path" ;;
esac
uid=$(id -u)
[ "$uid" != 0 ] || die "run as the user who installed it, not as root"

PREFIX="$HOME/Applications/Wallarium"
LOGS="$HOME/Library/Logs/wallarium"
SUPPORT="$HOME/Library/Application Support/wallarium"
CACHES="$HOME/Library/Caches/wallarium"
case "${XDG_DATA_HOME:-}" in
    /*) DATA=${XDG_DATA_HOME%/} ;;
    *) DATA="$HOME/.local/share" ;;
esac
INSTALL_JSON="$DATA/wallarium/install.json"

service="gui/$uid/$LABEL"
if launchctl print "$service" >/dev/null 2>&1; then
    note "stopping $LABEL"
    launchctl bootout "$service" || true
    tries=0
    while launchctl print "$service" >/dev/null 2>&1; do
        tries=$((tries + 1))
        [ "$tries" -le 70 ] || die "$LABEL is still loaded after bootout; nothing removed (launchctl print $service)"
        sleep 0.5
    done
fi
plist="$HOME/Library/LaunchAgents/$LABEL.plist"
if [ -f "$plist" ]; then
    rm -f "$plist"
    note "removed $plist"
fi
# The manager's per-start state directories (runtime data, never user data).
case "${TMPDIR:-}" in
    /?*)
        if [ -d "${TMPDIR%/}/wallarium-store" ]; then
            rm -rf "${TMPDIR%/}/wallarium-store"
            note "removed ${TMPDIR%/}/wallarium-store"
        fi ;;
esac

if [ -e "$PREFIX" ]; then
    # Only a directory this installer laid out: a bin/ with the engine, or its release.json.
    if [ -L "$PREFIX" ] || { [ ! -f "$PREFIX/release.json" ] && [ ! -f "$PREFIX/bin/wallarium" ]; }; then
        die "$PREFIX does not look like an installation of install.sh; remove it by hand"
    fi
    rm -rf "$PREFIX"
    note "removed $PREFIX"
fi

if [ -f "$INSTALL_JSON" ]; then
    if grep -q "\"engine\":\"$PREFIX/bin/wallarium\"" "$INSTALL_JSON"; then
        rm -f "$INSTALL_JSON"
        rmdir "$DATA/wallarium" 2>/dev/null || true
        note "removed $INSTALL_JSON"
    else
        note "kept $INSTALL_JSON: not written by this installer (its engine is elsewhere)"
    fi
fi

if [ -n "$purge" ]; then
    for dir in "$LOGS" "$SUPPORT" "$CACHES"; do
        if [ -e "$dir" ]; then
            rm -rf "$dir"
            note "removed $dir"
        fi
    done
else
    note "kept user data (remove with --purge): $LOGS, $SUPPORT, $CACHES"
fi
