#!/bin/bash
# Build and install wallarium for the current user on macOS (Apple Silicon), unsigned
# (ad-hoc signature only). Usage and the reasons for the layout: packaging/macos/README.md;
# decision `packaging/macos-install-script`.
#
#   packaging/macos/install.sh [--no-build]
#
# Builds and installs the binaries, install.json, the manager launcher and the LaunchAgent that
# runs `wallarium manager serve` at login with a new --state-dir on every start and what it
# remembers of the monitors in --intent-dir (decision `platform/macos-manager`). Wallpapers are chosen
# in wallarium-picker or written into config.toml, which this script leaves alone. A running agent is
# stopped first and started again on the new binaries.
#
# Written for the stock /bin/bash 3.2 of macOS and BSD tools: no bash 4 features, no GNU-only
# options, no arrays.
set -euo pipefail

LABEL=local.wallarium.manager
BINARIES="wallarium wlr-shader-worker wlr-script-worker wallarium-picker"
LAUNCHER_NAME=wallarium-session

die() { echo "install.sh: $*" >&2; exit 1; }
note() { echo "install.sh: $*"; }

usage() {
    sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'
}

# ---------------------------------------------------------------- options

build=1
while [ $# -gt 0 ]; do
    case "$1" in
        --no-build) build=; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown option: $1 (see --help)" ;;
    esac
done

# Values that end up in the plist, the launcher or install.json: absolute, no control characters
# and none of the characters install.json or the launcher would have to escape.
plain_path() {
    case "$2" in
        *[[:cntrl:]]*) die "$1 contains a control character" ;;
    esac
    case "$2" in
        /*) ;;
        *) die "$1 must be an absolute path: $2" ;;
    esac
    case "$2" in
        *\"*|*\\*|*\$*|*\`*) die "$1 must not contain \", \\, \$ or \`: $2" ;;
    esac
}

# ---------------------------------------------------------------- where

[ -n "${HOME:-}" ] || die "HOME is not set"
plain_path HOME "$HOME"
HOME=${HOME%/}
ROOT=$(cd "$(dirname "$0")/../.." && pwd -P)
uid=$(id -u)
[ "$uid" != 0 ] || die "run as the user who will see the wallpaper, not as root"

PREFIX="$HOME/Applications/Wallarium"
BIN="$PREFIX/bin"
AGENTS="$HOME/Library/LaunchAgents"
PLIST="$AGENTS/$LABEL.plist"
LOGS="$HOME/Library/Logs/wallarium"
# What the manager remembers on this machine: the monitors it has seen and what is stopped (--intent-dir). Kept
# by uninstall.sh unless --purge, as is the user's own config.toml one directory above.
MEMORY="$HOME/Library/Application Support/wallarium/manager"
LAUNCHER="$PREFIX/bin/$LAUNCHER_NAME"
# The reader of install.json (wlr-host-env `user_install_file`) looks under the XDG data
# directory on every system, macOS included.
case "${XDG_DATA_HOME:-}" in
    /*) DATA=${XDG_DATA_HOME%/} ;;
    *) DATA="$HOME/.local/share" ;;
esac
plain_path XDG_DATA_HOME "$DATA"
INSTALL_JSON="$DATA/wallarium/install.json"
TARGET=${CARGO_TARGET_DIR:-$ROOT/target}
case "$TARGET" in
    /*) ;;
    *) TARGET="$ROOT/$TARGET" ;;
esac
DOMAIN="gui/$uid"
SERVICE="$DOMAIN/$LABEL"

# ---------------------------------------------------------------- system checks

[ "$(uname -s)" = Darwin ] || die "macOS only (this is $(uname -s)); on Linux use tools/package.py"
[ "$(uname -m)" = arm64 ] || die "Apple Silicon (arm64) only; this Mac reports $(uname -m)"
version=$(sw_vers -productVersion)
case "${version%%.*}" in
    ''|*[!0-9]*) die "cannot read the macOS version: $version" ;;
esac
[ "${version%%.*}" -ge 14 ] || die "macOS 14 or newer is needed (the display link API); this is $version"
xcode-select -p >/dev/null 2>&1 || die "Xcode Command Line Tools are missing: run xcode-select --install"
if [ -n "$build" ]; then
    command -v cargo >/dev/null 2>&1 || die "cargo not found: install Rust with rustup (https://rustup.rs) and open a new terminal"
    command -v rustup >/dev/null 2>&1 || die "rustup not found: rust-toolchain.toml pins the toolchain, which only rustup installs"
fi

# Video needs a root-owned ffmpeg/ffprobe in a system directory (decisions
# `platform/trusted-external-tool`, `platform/macos-rule-610-unchanged`); Homebrew's is refused.
ffmpeg_hint() {
    local dir
    for dir in /usr/bin /bin /usr/local/bin /usr/sbin /sbin /usr/local/sbin; do
        if [ -e "$dir/ffmpeg" ]; then
            if [ -n "$(find "$dir/ffmpeg" -prune -user 0 ! -perm -0020 ! -perm -0002 -print)" ]; then
                note "video: $dir/ffmpeg is root-owned and will be used"
            else
                note "warning: $dir/ffmpeg is not root-owned or is writable by others; video wallpapers will be refused (README: Video)"
            fi
            return 0
        fi
    done
    if [ -e /opt/homebrew/bin/ffmpeg ]; then
        note "warning: Homebrew's ffmpeg is not trusted by the engine; video wallpapers will be refused (README: Video)"
    else
        note "note: no ffmpeg in the system directories; video wallpapers will be refused, scenes work (README: Video)"
    fi
}
ffmpeg_hint

# The engine admits its workers only when the file and every directory on the path belong to
# root or this user and are not writable by group or others; a world-writable directory passes
# only with the sticky bit (wlr-host-env `TrustedExecutable::verify_owned`). Checked before
# anything is written, on the part of the path that exists, and again once the layout exists.
check_trusted() {
    local path=$1 dir
    dir=$path
    while :; do
        if [ -L "$dir" ]; then
            die "$dir is a symbolic link; install under a home directory without links on its path"
        fi
        if [ -e "$dir" ]; then
            [ -n "$(find "$dir" -prune \( -user 0 -o -user "$uid" \) -print)" ] \
                || die "$dir belongs to another user; the engine would refuse the installed workers"
            if [ -d "$dir" ] && [ -n "$(find "$dir" -prune \( -perm -0020 -o -perm -0002 \) -print)" ] \
                && [ -z "$(find "$dir" -prune -perm -1000 -print)" ]; then
                die "$dir is writable by group or others; the engine would refuse the installed workers (chmod go-w '$dir')"
            fi
        fi
        [ "$dir" != / ] || break
        dir=$(dirname "$dir")
    done
}
check_trusted "$PREFIX"

# ---------------------------------------------------------------- build

if [ -n "$build" ]; then
    note "building release binaries; the first build takes a while"
    (cd "$ROOT" && CARGO_TARGET_DIR="$TARGET" cargo build --release --locked \
        -p wlr-app -p wlr-shader-worker -p wlr-script -p wlr-gui \
        --bin wallarium --bin wlr-shader-worker --bin wlr-script-worker --bin wallarium-picker)
fi

# A 64-bit arm64 Mach-O executable: magic cf fa ed fe, CPU type 0x0100000c (little-endian).
for name in $BINARIES; do
    file="$TARGET/release/$name"
    [ -f "$file" ] || die "$file is missing; build first or drop --no-build"
    header=$(od -An -tx1 -N8 "$file" | tr -d ' \n')
    [ "$header" = cffaedfe0c000001 ] || die "$file is not an arm64 Mach-O executable (header $header)"
done

# ---------------------------------------------------------------- stage

[ -d "$HOME/Applications" ] || mkdir -m 0755 "$HOME/Applications"
[ -d "$PREFIX" ] || mkdir -m 0755 "$PREFIX"
chmod 0755 "$PREFIX"
check_trusted "$PREFIX"

stage=$(mktemp -d "$PREFIX/.bin.new.XXXXXX")
trap 'rm -rf "$stage"' EXIT
chmod 0755 "$stage"
for name in $BINARIES; do
    cp "$TARGET/release/$name" "$stage/$name"
    chmod 0755 "$stage/$name"
    # Apple Silicon runs only signed code; an ad-hoc signature is enough for a local build.
    codesign --force --sign - "$stage/$name"
done
# The LaunchAgent's manager launcher. A new state directory on every start: a Store left unclean
# by a crash is never opened again (macOS has no service authority to recover it), the wallpapers
# come from config.toml, and workers of a dead manager stop on their own. TMPDIR is the
# per-user private directory where the manager publishes its link for the picker; launchd may
# not set it, so it falls back to the same directory from getconf.
cat > "$stage/$LAUNCHER_NAME" <<EOF
#!/bin/sh
# Written by packaging/macos/install.sh: the manager launcher of the LaunchAgent $LABEL
# (decision \`platform/macos-manager\`).
set -eu
TMPDIR=\${TMPDIR:-\$(getconf DARWIN_USER_TEMP_DIR)}
export TMPDIR
# Per-start state is separate from the control and GUI sockets in TMPDIR/wallarium.
runs="\${TMPDIR%/}/wallarium-store"
mkdir -p "\$runs"
chmod 0700 "\$runs"
# Only one manager runs under this agent: earlier per-start directories are dead.
find "\$runs" -mindepth 1 -maxdepth 1 -exec rm -rf {} +
state=\$(mktemp -d "\$runs/XXXXXXXX")
memory="$MEMORY"
mkdir -p "\$memory"
chmod 0700 "\$memory"
exec "$BIN/wallarium" manager serve --state-dir "\$state" --intent-dir "\$memory"
EOF
chmod 0755 "$stage/$LAUNCHER_NAME"
# A local build carries no quarantine; this only clears one copied in from a download.
xattr -dr com.apple.quarantine "$stage" 2>/dev/null || true

commit=$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)
if [ "$commit" != unknown ] && [ -n "$(git -C "$ROOT" status --porcelain --untracked-files=no 2>/dev/null)" ]; then
    commit="$commit-dirty"
fi
release_tmp=$(mktemp "$PREFIX/.release.XXXXXX")
printf '{"commit":"%s","installed":"%s","binaries":["wallarium","wlr-shader-worker","wlr-script-worker","wallarium-picker"]}\n' \
    "$commit" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$release_tmp"
chmod 0644 "$release_tmp"

# ---------------------------------------------------------------- stop the agent

loaded() { launchctl print "$1" >/dev/null 2>&1; }
stop_agent() {
    local label=$1 service=$2 tries=0
    loaded "$service" || return 0
    note "stopping $label"
    launchctl bootout "$service" || true
    while loaded "$service"; do
        tries=$((tries + 1))
        [ "$tries" -le 70 ] || die "$label is still loaded after bootout; see: launchctl print $service"
        sleep 0.5
    done
}
stop_agent "$LABEL" "$SERVICE"

# ---------------------------------------------------------------- switch

if [ -d "$BIN" ]; then
    old=$(mktemp -d "$PREFIX/.bin.old.XXXXXX")
    mv "$BIN" "$old/bin"
    mv "$stage" "$BIN"
    rm -rf "$old"
else
    mv "$stage" "$BIN"
fi
trap - EXIT
mv "$release_tmp" "$PREFIX/release.json"
note "installed $BIN ($commit)"

# install.json, schema 2 (wlr-host-env install.rs): service_unit is the launchd label the picker
# controls; the manager takes the worker paths from here. No browser runtime, so no cef_runtime.
mkdir -p "$DATA"
[ -d "$DATA/wallarium" ] || mkdir -m 0700 "$DATA/wallarium"
json_tmp=$(mktemp "$DATA/wallarium/.install.XXXXXX")
printf '{"version":2,"service_unit":"%s","launcher":"%s","engine":"%s","workers":{"shader":"%s","script":"%s"}}\n' \
    "$LABEL" "$LAUNCHER" "$BIN/wallarium" "$BIN/wlr-shader-worker" "$BIN/wlr-script-worker" > "$json_tmp"
chmod 0600 "$json_tmp"
mv "$json_tmp" "$INSTALL_JSON"

# ---------------------------------------------------------------- agent

xml() { printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'; }
arg() { printf '    <string>%s</string>\n' "$(xml "$1")"; }

mkdir -p "$AGENTS"
plist_tmp=$(mktemp "$AGENTS/.$LABEL.XXXXXX")
{
    cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Written by packaging/macos/install.sh; every install rewrites it. -->
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>$LABEL</string>
  <key>ProgramArguments</key>
  <array>
EOF
    arg "$LAUNCHER"
    cat <<EOF
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>ExitTimeOut</key>
  <integer>30</integer>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>LimitLoadToSessionType</key>
  <string>Aqua</string>
  <key>StandardOutPath</key>
  <string>$(xml "$LOGS/engine.out.log")</string>
  <key>StandardErrorPath</key>
  <string>$(xml "$LOGS/engine.err.log")</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>RUST_BACKTRACE</key>
    <string>1</string>
  </dict>
</dict>
</plist>
EOF
} > "$plist_tmp"
chmod 0644 "$plist_tmp"
if command -v plutil >/dev/null 2>&1; then
    plutil -lint "$plist_tmp" >/dev/null || { rm -f "$plist_tmp"; die "generated plist is invalid"; }
fi
mv "$plist_tmp" "$PLIST"
note "wrote $PLIST"

mkdir -p "$LOGS"
chmod 0700 "$LOGS"
for log in engine.out.log engine.err.log; do
    if [ -f "$LOGS/$log" ]; then mv -f "$LOGS/$log" "$LOGS/$log.1"; fi
done
launchctl bootstrap "$DOMAIN" "$PLIST" || die "launchctl bootstrap failed; see: launchctl print $SERVICE and $LOGS"
note "started $LABEL; check: launchctl print $SERVICE | grep -E 'state|last exit'; logs: $LOGS"
note "choose wallpapers in $BIN/wallarium-picker (keep them outside Desktop, Documents, Downloads and iCloud: README)"
