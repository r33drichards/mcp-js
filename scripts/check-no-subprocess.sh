#!/usr/bin/env bash
# Trace native calls too. The host and V8 may create threads, never workers in
# another process. Run this around the host alone, after generating bindings.
set -euo pipefail
traces="$(mktemp -d)"
trap 'rm -rf "$traces"' EXIT
strace -ff -o "$traces/task" -e trace=clone,clone3,fork,vfork -- "$@"
awk '
  /^(clone3?|v?fork)\(/ && !/CLONE_THREAD/ {
    print "Unexpected subprocess in embedded test: " $0
    failed = 1
  }
  END { exit failed }
' "$traces"/task.* >&2
