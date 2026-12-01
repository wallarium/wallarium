#!/usr/bin/env bash
# Remove the abandoned user prefix left by the 16.11 install with marker version 1,
# an empty releases/ and a never-published .staging/. package.py no longer has a prefix model
# (decision `packaging/no-prefix-model`). Removal proceeds only after every check below passes.
#
# Usage: tools/drop-stale-package-prefix.sh [--dry-run] [PREFIX]
#   PREFIX defaults to ${XDG_DATA_HOME:-$HOME/.local/share}/wallarium/package.
#   --dry-run runs the checks and reports, never deletes.
set -euo pipefail
export LC_ALL=C
shopt -s dotglob nullglob

usage() {
    echo "usage: $0 [--dry-run] [PREFIX]" >&2
    exit 2
}

dry_run=0
prefix=""
for argument in "$@"; do
    case "$argument" in
        --dry-run) dry_run=1 ;;
        -*) usage ;;
        *) [[ -z "$prefix" ]] || usage; prefix="$argument" ;;
    esac
done
data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
prefix="${prefix:-$data_home/wallarium/package}"
kind="wallarium-user-prefix"

die() {
    echo "refused: $*; nothing removed" >&2
    exit 1
}

# Check each component before using it, including components later cancelled by '..'.
input="$prefix"
[[ "$input" == /* ]] || input="$PWD/$input"
[[ "$input" != *$'\n'* ]] || die "newline in prefix path"
IFS=/ read -r -a components <<< "$input"
prefix=/
for component in "${components[@]}"; do
    case "$component" in
        '' | .) ;;
        ..) prefix="${prefix%/*}"; prefix="${prefix:-/}" ;;
        *)
            if [[ -d "$prefix" && ! -x "$prefix" ]]; then
                die "cannot search $prefix"
            fi
            prefix="${prefix%/}/$component"
            [[ ! -L "$prefix" ]] || die "$prefix is a symlink"
            ;;
    esac
done
[[ "$prefix" != / ]] || die "the prefix resolves to /"
if [[ ! -e "$prefix" ]]; then
    echo "already removed: $prefix"
    exit 0
fi
[[ "$(readlink -f -- "$input")" == "$prefix" ]] || die "cannot resolve $input to $prefix"
[[ -d "$prefix" ]] || die "$prefix is not a directory"
uid="$(id -u)" || die "cannot determine current uid"
owner="$(stat -c %u -- "$prefix")" || die "cannot determine owner of $prefix"
[[ "$owner" == "$uid" ]] || die "$prefix is not owned by uid $uid"

# Acquire the retired installer's lock before inspecting the contents.
command -v flock >/dev/null || die "flock not found"
lock="$prefix/.package.lock"
[[ -e "$lock" || -L "$lock" ]] || die ".package.lock is missing; the retired installer's lock cannot be taken"
[[ -f "$lock" && ! -L "$lock" ]] || die ".package.lock is not a regular file"
exec 9<"$lock" || die "cannot open $lock for locking"
flock -n 9 || die "lock is held or unavailable: $lock"

check_lock() {
    [[ "$lock" -ef /proc/self/fd/9 ]] || die "lock target changed: $lock"
    [[ ! -L "$lock" ]] || die ".package.lock became a symlink"
}
check_lock

inside() {
    [[ "$1" == "$prefix" || "$1" == "$prefix/"* ]]
}

check_mounts() {
    local mounts mount_point decoded
    mounts="$(cat /proc/self/mountinfo)" || die "cannot read mount information"
    [[ -n "$mounts" ]] || die "mount information is empty"
    # The fifth field is the mount point, including bind mounts on the same device.
    while read -r _ _ _ _ mount_point _; do
        decoded="${mount_point//\\040/ }"
        decoded="${decoded//\\011/$'\t'}"
        decoded="${decoded//\\012/$'\n'}"
        decoded="${decoded//\\134/\\}"
        if inside "$decoded"; then
            die "mount point at $decoded"
        fi
    done <<< "$mounts"
}
check_mounts

# Layout left by the retired installer before it published a release.
[[ -r "$prefix" && -x "$prefix" ]] || die "cannot list $prefix"
for path in "$prefix"/*; do
    name="${path##*/}"
    case "$name" in
        package.json | .package.lock | releases) ;;
        .staging) [[ -d "$path" && ! -L "$path" ]] || die ".staging is not a directory" ;;
        .package-marker-*)
            [[ "$name" =~ ^\.package-marker-[0-9a-f]{32}$ && -f "$path" && ! -L "$path" ]] \
                || die "invalid package marker: $path"
            ;;
        *) die "unexpected entry: $name in $prefix" ;;
    esac
done

marker="$prefix/package.json"
[[ -f "$marker" && ! -L "$marker" ]] || die "$marker is not a regular file"
if ! cmp -s -- "$marker" <(printf '{"kind":"%s","version":1}\n' "$kind") \
    && ! cmp -s -- "$marker" <(printf '{"kind":"%s","version":2}\n' "$kind"); then
    die "package.json is not a $kind marker of version 1 or 2 (a foreign directory)"
fi

releases="$prefix/releases"
if [[ -e "$releases" || -L "$releases" ]]; then
    [[ -d "$releases" && ! -L "$releases" ]] || die "releases is not a directory"
    entry="$(find "$releases" -mindepth 1 -maxdepth 1 -printf x -quit)" || die "cannot list $releases"
    [[ -z "$entry" ]] || die "releases/ is not empty (a published release)"
fi

prefix_device="$(stat -c %d -- "$prefix")" || die "cannot identify device for $prefix"
devices="$(find "$prefix" -xdev -type d -exec stat -c %d -- {} +)" \
    || die "cannot inspect directory devices in $prefix"
while IFS= read -r device; do
    [[ "$device" == "$prefix_device" ]] || die "directory on another device in $prefix"
done <<< "$devices"

# References: the resolved path followed by a non-path character or the end of the line, so
# `<prefix>-other` does not count and `<prefix>/...` or `"<prefix>"` does.
escaped="$(printf '%s' "$prefix" | sed 's/[][\\.*^$+?(){}|]/\\&/g')"
pattern="${escaped}([^A-Za-z0-9._+-]|\$)"
references=()

scan_text() {
    local description="$1" status
    shift
    # Read to EOF so a read error is visible even if an earlier line matched.
    if grep -aE -e "$pattern" -- "$@" >/dev/null; then
        references+=("$description")
    else
        status=$?
        ((status == 1)) || die "cannot read $description"
    fi
}

check_search_path() {
    local parent="$1"
    while [[ "$parent" == */* ]]; do
        parent="${parent%/*}"
        if [[ -d "$parent" ]]; then
            [[ -x "$parent" ]] || die "cannot search $parent"
            break
        fi
    done
}

scan_reference() {
    local file="$1" description="$2" target
    [[ -e "$file" || -L "$file" ]] || return 0
    target="$(realpath -m -- "$file")" || die "cannot resolve $file"
    if inside "$target"; then
        references+=("$description (resolves to $target)")
        return
    fi
    if [[ -L "$file" ]]; then
        check_search_path "$target"
    fi
    if [[ -f "$file" ]]; then
        scan_text "$description" "$file"
    fi
}

scan_unit_dir() {
    local dir="$1" file scan_fd scan_pid
    check_search_path "$dir"
    [[ -d "$dir" || -L "$dir" ]] || return 0
    if [[ ! -L "$dir" ]]; then
        scan_reference "$dir" "user unit directory $dir"
    fi
    # Follow linked unit trees. A traversal error (including a filesystem loop)
    # prevents deletion instead of silently skipping part of the tree.
    exec {scan_fd}< <(find -L "$dir" \( -type f -o -type l -o -xtype l \) -print0)
    scan_pid=$!
    while IFS= read -r -d '' file <&"$scan_fd"; do
        scan_reference "$file" "user unit file $file"
    done
    exec {scan_fd}<&-
    wait "$scan_pid" || die "cannot scan user units in $dir"
}

command -v systemctl >/dev/null || die "systemctl not found; user units cannot be checked"
config_home="${XDG_CONFIG_HOME:-$HOME/.config}"
unit_dirs=("$config_home/systemd/user" "$HOME/.config/systemd/user"
           "$config_home/systemd/user.control" "$data_home/systemd/user"
           "$HOME/.local/share/systemd/user" /etc/systemd/user)
if [[ -n "${XDG_RUNTIME_DIR:-}" ]]; then
    unit_dirs+=("$XDG_RUNTIME_DIR/systemd/"{user,user.control,generator,generator.early,generator.late,transient})
fi
declare -A scanned=()
for dir in "${unit_dirs[@]}"; do
    [[ -z "${scanned[$dir]+seen}" ]] || continue
    scanned[$dir]=1
    scan_unit_dir "$dir"
done
units="$(systemctl --user list-unit-files --no-legend --no-pager)" \
    || die "systemctl --user list-unit-files failed"
while read -r unit _; do
    [[ -n "$unit" ]] || continue
    unit_text="$(systemctl --user cat --no-pager -- "$unit")" \
        || die "systemctl --user cat $unit failed"
    scan_text "systemctl --user cat $unit" <<< "$unit_text"
done <<< "$units"
bin_dir="$HOME/.local/bin"
check_search_path "$bin_dir"
scan_reference "$bin_dir" "$bin_dir"
if [[ -d "$bin_dir" ]]; then
    [[ -r "$bin_dir" && -x "$bin_dir" ]] || die "cannot list $bin_dir"
    for file in "$bin_dir"/*; do
        scan_reference "$file" "$file"
    done
fi
install="$data_home/wallarium/install.json"
check_search_path "$install"
scan_reference "$install" "$install"
# Tests substitute only the process tree. Lock identity and mounts use the real /proc/self.
proc_root="${WLR_DROP_PREFIX_PROC:-/proc}"
[[ -d "$proc_root" && -r "$proc_root" && -x "$proc_root" ]] || die "cannot list $proc_root"
# Unreadable entries prove nothing about prefix use. Report permission failures for same-uid
# processes, skip missing entries silently, and refuse on other errors.
for process in "$proc_root"/[0-9]*; do
    pid="${process##*/}"
    [[ "$pid" =~ ^[0-9]+$ ]] || continue
    if ! owner="$(stat -c %u -- "$process")"; then
        [[ -d "$process" ]] || continue
        die "cannot inspect process $pid"
    fi
    # Processes owned by another uid cannot access this user's 0700 prefix.
    [[ "$owner" == "$uid" ]] || continue
    process_references=()
    unreadable_entries=()
    for entry in exe cwd maps; do
        if [[ "$entry" == maps ]]; then
            if error="$(grep -aE -e "$pattern" -- "$process/maps" 2>&1 >/dev/null)"; then
                process_references+=("process $pid maps")
                continue
            elif [[ "$?" == 1 && -z "$error" ]]; then
                continue
            fi
        elif target="$(readlink -v -- "$process/$entry" 2>&1)"; then
            target="${target% (deleted)}"
            if inside "$target"; then
                process_references+=("process $pid $entry $target")
            fi
            continue
        else
            error="$target"
        fi
        [[ -d "$process" ]] || continue 2
        case "${error##*: }" in
            "Permission denied" | "Operation not permitted") unreadable_entries+=("$entry") ;;
            "No such file or directory") ;;
            *) die "cannot inspect process $pid" ;;
        esac
    done
    if (("${#unreadable_entries[@]}")); then
        comm="$(cat -- "$process/comm" 2>/dev/null)" || comm='?'
        printf 'skipped process %s (%s): %s not readable\n' \
            "$pid" "${comm//$'\n'/\\n}" "${unreadable_entries[*]}" >&2
    fi
    references+=("${process_references[@]}")
done

if ((${#references[@]})); then
    for reference in "${references[@]}"; do
        echo "referenced by $reference" >&2
    done
    die "$prefix is still referenced"
fi

size="$(du -shx -- "$prefix" | cut -f1)" || die "cannot size $prefix"
if ((dry_run)); then
    echo "dry-run: all checks passed; would remove $prefix ($size)"
    exit 0
fi
check_mounts
check_lock
rm -rf --one-file-system -- "$prefix"
echo "removed $prefix ($size)"
