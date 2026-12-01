#!/bin/sh
# Rust vs upstream linux-wallpaperengine on the desktop.
# Thin entry for tools/upstream_compare.py; see its docstring for method,
# scene lists (full / short) and protocols (nov13 / quick / --smoke).
#
#   tools/heavy.sh tools/upstream_compare.sh --set short --protocol nov13
exec /usr/bin/python3 -I "$(dirname "$0")/upstream_compare.py" "$@"
