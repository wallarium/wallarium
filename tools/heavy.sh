#!/bin/sh
# Run one heavy command (cargo build/test/clippy/nextest, compat_run, capture,
# parity, measurements) in one of the machine-wide heavy slots.
#
#   tools/heavy.sh [--exclusive] [--no-pause-wait] [--] <command> [args...]
#
# - Three slots: artifacts/cargo-heavy.slot{0,1,2}.lock of the MAIN checkout
#   (found through the git common dir, so the same slots from every worktree).
#   A normal command passes the turnstile artifacts/cargo-heavy.gate.lock
#   briefly, takes the first free slot (waits for any one), then lets the gate go,
#   and exports CARGO_BUILD_JOBS=4; a set value is kept only when it is a number
#   from 1 to 4 (an explicit -j on the cargo command line still wins in cargo).
# - --exclusive (full train gate, release build, compat) takes the gate and holds
#   it, so no new command gets in, then takes all slots in order 0,1,2, waiting
#   for the running ones, and exports CARGO_BUILD_JOBS=6; a set value is kept
#   only when it is a number from 1 to 6.
# - With the slot(s) held, waits while artifacts/PAUSE-HEAVY exists;
#   --no-pause-wait is for the one who set the flag himself.
# - Then waits while MemAvailable is below HEAVY_MIN_MEM_GB (default 6), polling
#   every 10 s; the reason is logged once.
# - Exports RUSTC_WRAPPER=sccache if the variable is unset and sccache is in PATH.
#   A set value is kept, including an empty value.
# - Runs the command with nice -n 15 ionice -c3.
# - Holds the slot(s) at most HEAVY_TIMEOUT (default 45m, N|Ns|Nm|Nh, max 120m):
#   then the command's process group gets SIGTERM, SIGKILL 60 s later, and the
#   slots are released. The command never inherits a lock descriptor, so a
#   leaked child cannot keep a slot.
# - Appends start/end lines to artifacts/heavy-lock.log: time, pid, slot
#   (0|1|2|exclusive), cwd, command, outcome (ok | exit=N | timeout).
# - Before the command (both modes): if the cached target sizes in Git's linked
#   worktrees sum above HEAVY_WORKTREE_TARGET_BUDGET (default 120G), deletes the
#   target/ of the least recently used worktrees (last cwd in the log, else target
#   mtime) until the sum is below 80 % of it, logging `gc-worktree <path> <size>
#   idle=<hours>`. Never: this worktree, the main checkout, a worktree used less
#   than 2 h ago, or one with a live cargo/rustc/nextest/heavy.sh (cwd or args in
#   /proc). Sizes: artifacts/worktree-target-size/<name>, refreshed by a background
#   du after each run (this worktree, and others older than 6 h).
# Exit status is the command's (124/137 on timeout, 2 on wrapper misuse).
#
# Test hooks: HEAVY_ARTIFACTS overrides the artifacts directory,
# HEAVY_PAUSE_POLL the pause-flag poll interval in seconds (default 30),
# HEAVY_SLOT_POLL the free-slot poll interval (default 2), HEAVY_MEMINFO the
# meminfo file (default /proc/meminfo), HEAVY_MEM_POLL its poll interval (10),
# HEAVY_WORKTREES uses the children of this directory instead of Git discovery
# (without it and with HEAVY_ARTIFACTS set there is no cleanup), HEAVY_PROC /proc,
# HEAVY_WAIT_REFRESH=1 waits for the background size refresh before exiting.
set -u

prog=heavy.sh
max_seconds=7200
slots='0 1 2'

usage() {
    echo "usage: $prog [--exclusive] [--no-pause-wait] [--] <command> [args...]" >&2
    exit 2
}

# N, Ns, Nm, Nh -> seconds on stdout.
to_seconds() {
    num=${1%[smh]}
    unit=${1#"$num"}
    case $num in '' | *[!0-9]*) return 1 ;; esac
    while :; do
        case $num in 0?*) num=${num#0} ;; *) break ;; esac
    done
    case $unit in
        '' | s) echo "$num" ;;
        m) echo $((num * 60)) ;;
        h) echo $((num * 3600)) ;;
        *) return 1 ;;
    esac
}

pause_wait=1
# cap_jobs MAX: CARGO_BUILD_JOBS stays as set only when it is 1..MAX, else MAX.
cap_jobs() {
    case "${CARGO_BUILD_JOBS:-}" in
        ''|*[!0-9]*) CARGO_BUILD_JOBS=$1 ;;
        *) if [ "$CARGO_BUILD_JOBS" -lt 1 ] || [ "$CARGO_BUILD_JOBS" -gt "$1" ]; then
               CARGO_BUILD_JOBS=$1
           fi ;;
    esac
    export CARGO_BUILD_JOBS
}

exclusive=0
while :; do
    case ${1-} in
        --no-pause-wait) pause_wait=0; shift ;;
        --exclusive) exclusive=1; shift ;;
        --) shift; break ;;
        *) break ;;
    esac
done
[ $# -gt 0 ] || usage

limit=${HEAVY_TIMEOUT:-45m}
if ! secs=$(to_seconds "$limit") || [ "$secs" -le 0 ]; then
    echo "$prog: bad HEAVY_TIMEOUT=$limit (expected N, Ns, Nm or Nh)" >&2
    exit 2
fi
if [ "$secs" -gt "$max_seconds" ]; then
    echo "$prog: HEAVY_TIMEOUT=$limit is above the 120m ceiling" >&2
    exit 2
fi

min_mem=${HEAVY_MIN_MEM_GB:-6}
case $min_mem in '' | *[!0-9]*)
    echo "$prog: bad HEAVY_MIN_MEM_GB=$min_mem (expected whole GB)" >&2
    exit 2 ;;
esac
meminfo=${HEAVY_MEMINFO:-/proc/meminfo}

budget=${HEAVY_WORKTREE_TARGET_BUDGET:-120G}
if ! budget_kb=$(numfmt --from=iec --to-unit=1024 --round=down -- "$budget" 2>/dev/null) \
    || [ "$budget_kb" -le 0 ]; then
    echo "$prog: bad HEAVY_WORKTREE_TARGET_BUDGET=$budget (expected N, NK, NM, NG or NT)" >&2
    exit 2
fi
worktree_dir=${HEAVY_WORKTREES:-}
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd) || exit 2
if [ -n "${HEAVY_ARTIFACTS:-}" ]; then
    dir=$HEAVY_ARTIFACTS
else
    common=$(git -C "$here" rev-parse --path-format=absolute --git-common-dir) || exit 2
    dir=$(dirname -- "$common")/artifacts
fi

# One absolute worktree path per line. Git lists the main checkout first.
list_worktrees() {
    if [ -n "$worktree_dir" ]; then
        base=$(CDPATH='' cd -- "$worktree_dir" 2>/dev/null && pwd -P) || return 0
        for w in "$base"/*; do
            [ -d "$w" ] || continue
            [ -z "$main" ] || [ "$(CDPATH='' cd -- "$w" && pwd -P)" != "$main" ] || continue
            printf '%s\n' "$w"
        done
    else
        printf '%s\n' "$git_worktrees" | sed -n '2,$p'
    fi
}

worktrees=
main=
if [ -n "$worktree_dir" ] || [ -z "${HEAVY_ARTIFACTS:-}" ]; then
    git_worktrees=$(git -C "$here" worktree list --porcelain 2>/dev/null | sed -n 's/^worktree //p')
    main=$(printf '%s\n' "$git_worktrees" | sed -n '1p')
    worktrees=$(list_worktrees)
fi
# This worktree: git top level of cwd, else cwd.
current=$(git -C "$PWD" rev-parse --show-toplevel 2>/dev/null) || current=$PWD
mkdir -p -- "$dir" || exit 2
gate=$dir/cargo-heavy.gate.lock
pause=$dir/PAUSE-HEAVY
log=$dir/heavy-lock.log

cmd=$*
slot=
note() {
    printf '%s pid=%s slot=%s cwd=%s %s cmd=%s\n' \
        "$(date -Iseconds)" "$$" "$slot" "$PWD" "$1" "$cmd" >>"$log"
}

exec 3<&0           # background jobs get /dev/null as stdin otherwise
exec 8>>"$gate" || exit 2
flock 8 || exit 2
if [ "$exclusive" = 1 ]; then
    # Keep the gate: new commands stop at it while we wait for the running ones.
    # Fixed order 0,1,2 on fds 5,6,7.
    fd=5
    for n in $slots; do
        eval "exec $fd>>\"\$dir/cargo-heavy.slot$n.lock\"" || exit 2
        flock "$fd" || exit 2
        fd=$((fd + 1))
    done
    slot=exclusive
    cap_jobs 6
else
    while [ -z "$slot" ]; do
        for n in $slots; do
            exec 9>>"$dir/cargo-heavy.slot$n.lock" || exit 2
            if flock -n 9; then slot=$n; break; fi
            exec 9>&-
        done
        [ -n "$slot" ] || sleep "${HEAVY_SLOT_POLL:-2}"
    done
    flock -u 8
    exec 8>&-
    cap_jobs 4
fi

if [ "$pause_wait" = 1 ] && [ -e "$pause" ]; then
    echo "$prog: waiting for $pause to be removed" >&2
    while [ -e "$pause" ]; do sleep "${HEAVY_PAUSE_POLL:-30}"; done
fi

# MemAvailable in kB, or empty when the file has no such line.
mem_available() {
    awk '$1 == "MemAvailable:" { print $2; exit }' "$meminfo" 2>/dev/null
}
need_kb=$((min_mem * 1024 * 1024))
told=0
while avail=$(mem_available) && [ -n "$avail" ] && [ "$avail" -lt "$need_kb" ]; do
    if [ "$told" = 0 ]; then
        note "wait reason=memory available=$((avail / 1024))MB need=${min_mem}GB"
        echo "$prog: MemAvailable $((avail / 1024))MB < ${min_mem}GB, waiting" >&2
        told=1
    fi
    sleep "${HEAVY_MEM_POLL:-10}"
done

sizes=$dir/worktree-target-size
proc=${HEAVY_PROC:-/proc}

# "<cwd> <args>" of every live cargo, rustc, nextest or heavy.sh.
busy_processes() {
    for p in "$proc"/[0-9]*; do
        comm=$(cat "$p/comm" 2>/dev/null) || continue
        args=$(tr '\0' ' ' <"$p/cmdline" 2>/dev/null) || args=
        case $comm in
            cargo | rustc | cargo-nextest | nextest) ;;
            *) case $args in *heavy.sh*) ;; *) continue ;; esac ;;
        esac
        printf '%s %s\n' "$(readlink "$p/cwd" 2>/dev/null)" "$args"
    done
}

# Latest log timestamp with cwd at or below this worktree.
last_used() {
    WORKTREE_PATH=$1 awk '
    BEGIN {
        path = ENVIRON["WORKTREE_PATH"]
        action = " (start limit=[0-9]+s|end outcome=[^ ]+ rc=[0-9]+ wall=[0-9]+s"
        action = action "|wait reason=memory available=[0-9]+MB need=[0-9]+GB"
        action = action "|gc-worktree .* [0-9]+MB idle=[0-9]+h) cmd=.*$"
    }
    {
        cwd = $0
        if (!sub(/^[^ ]+ pid=[^ ]+ slot=[^ ]+ cwd=/, "", cwd)) next
        if (!sub(action, "", cwd)) next
        if ((cwd == path || index(cwd, path "/") == 1) && $1 > latest) latest = $1
    } END { if (latest != "") print latest }' "$log" 2>/dev/null
}

cached_kb() {
    kb=$(cat "$sizes/$1" 2>/dev/null) || kb=0
    case $kb in '' | *[!0-9]*) kb=0 ;; esac
    echo "$kb"
}

# LRU cleanup of worktree target dirs over the budget; one runner at a time.
gc_worktrees() {
    [ -n "$worktrees" ] || return 0
    total=0
    while IFS= read -r w; do
        [ -n "$w" ] && [ -d "$w/target" ] || continue
        total=$((total + $(cached_kb "${w##*/}")))
    done <<EOF
$worktrees
EOF
    [ "$total" -gt "$budget_kb" ] || return 0
    exec 4>>"$dir/worktree-gc.lock" || return 0
    if flock -n 4; then
        now=$(date +%s)
        busy=$(busy_processes)
        here_real=$(CDPATH='' cd -- "$current" 2>/dev/null && pwd -P) || here_real=$current
        while IFS= read -r w; do
            [ -n "$w" ] && [ -d "$w/target" ] || continue
            [ "$(CDPATH='' cd -- "$w" && pwd -P)" != "$here_real" ] || continue
            stamp=$(last_used "$w")
            if [ -n "$stamp" ]; then
                epoch=$(date -d "$stamp" +%s 2>/dev/null) || continue
            else
                epoch=$(stat -c %Y -- "$w/target") || continue
            fi
            [ $((now - epoch)) -ge 7200 ] || continue
            case "$busy " in *"$w/"* | *"$w "*) continue ;; esac
            printf '%s %s\n' "$epoch" "$w"
        done <<EOF | sort -n | while IFS= read -r candidate; do
$worktrees
EOF
            [ "$total" -ge $((budget_kb * 8 / 10)) ] || break
            epoch=${candidate%% *}
            w=${candidate#* }
            kb=$(cached_kb "${w##*/}")
            rm -rf -- "$w/target"
            rm -f -- "$sizes/${w##*/}"
            total=$((total - kb))
            note "gc-worktree $w $((kb / 1024))MB idle=$(((now - epoch) / 3600))h"
        done
    fi
    exec 4>&-
}
gc_worktrees

if [ -z "${RUSTC_WRAPPER+x}" ] && command -v sccache >/dev/null 2>&1; then
    export RUSTC_WRAPPER=sccache
fi

note "start limit=${secs}s"
started=$(date +%s)
# timeout makes its own process group and signals the whole group on expiry.
child=
trap 'stop=1; [ -z "$child" ] || kill -TERM "$child" 2>/dev/null' TERM INT HUP
timeout --signal=TERM --kill-after=60s "${secs}s" nice -n 15 ionice -c3 "$@" \
    <&3 3<&- 5>&- 6>&- 7>&- 8>&- 9>&- &
child=$!
[ -z "${stop-}" ] || kill -TERM "$child" 2>/dev/null
wait "$child"
rc=$?
while kill -0 "$child" 2>/dev/null; do   # wait was interrupted by a trapped signal
    wait "$child"
    rc=$?
done
trap - TERM INT HUP
wall=$(($(date +%s) - started))

if [ "$rc" = 0 ]; then
    outcome=ok
elif { [ "$rc" = 124 ] || [ "$rc" = 137 ]; } && [ "$wall" -ge "$secs" ]; then
    outcome=timeout
    echo "$prog: '$cmd' exceeded HEAVY_TIMEOUT=$limit; terminated, slots released" >&2
else
    outcome=exit=$rc
fi
note "end outcome=$outcome rc=$rc wall=${wall}s"

# Refresh cached target sizes in the background: this worktree always, the others
# when their entry is missing or older than 6 h. One refresher at a time.
if [ -n "$worktrees" ]; then
    (
        exec 4>>"$dir/worktree-target-size.lock" && flock -n 4 || exit 0
        mkdir -p -- "$sizes" || exit 0
        while IFS= read -r w; do
            [ -n "$w" ] || continue
            t=$w/target
            [ -d "$t" ] || continue
            name=${w##*/}
            if [ "$w" != "$current" ] && [ -n "$(find "$sizes/$name" -mmin -360 2>/dev/null)" ]; then
                continue
            fi
            kb=$(nice -n 19 ionice -c3 du -sk -- "$t" 2>/dev/null | cut -f1)
            [ -n "$kb" ] && [ -d "$t" ] || continue
            printf '%s\n' "$kb" >"$sizes/.$name.$$" && mv -f -- "$sizes/.$name.$$" "$sizes/$name"
        done <<EOF
$worktrees
EOF
    ) </dev/null >/dev/null 2>&1 3<&- 5>&- 6>&- 7>&- 8>&- 9>&- &
    if [ "${HEAVY_WAIT_REFRESH-}" = 1 ]; then
        wait "$!"
    fi
fi
exit "$rc"
