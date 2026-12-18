#!/usr/bin/env bash
# Run in the target userspace, with no build tools or V8 paths in the environment.
set -euo pipefail
stage="$(realpath "$1")"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
test "$(uname -m)" = x86_64
readelf -d "$stage/kit/libmcp_v8_uniffi.so" > dynamic
if grep -E 'RPATH|RUNPATH|/nix/store/' dynamic; then exit 1; fi
if [[ "$2" == *-musl ]]; then
  test -x /lib/ld-musl-x86_64.so.1
  grep -Eq 'Shared library: \[libc(\.musl-x86_64)?\.so(\.1)?\]' dynamic
  if grep -E 'libc\.so\.6|ld-linux' dynamic; then exit 1; fi
else
  grep -F 'Shared library: [libc.so.6]' dynamic
fi
"$stage/static-probe"
"$stage/rust-tests" embedded_v8_sandbox snapshot_content_id_tests snapshot_profile --test-threads=1
export PYTHONPATH="$stage/kit/python"
export PYTHONDONTWRITEBYTECODE=1
bash "$root/scripts/check-no-subprocess.sh" python3 "$root/scripts/python-uniffi-library-smoke.py" --package
python3 -m unittest discover -s "$root/python/tests"
PYTHONPATH="$stage/sandbox" python3 "$root/scripts/ci/check-embedded-runtimes.py"

# Loading two different V8 builds into a single process is unsupported.
for writer in legacy sandbox; do
  reader=legacy
  if [[ "$writer" == legacy ]]; then reader=sandbox; fi
  mkdir "$writer"
  PYTHONPATH="$stage/$writer" python3 "$root/scripts/ci/check-heap-upgrade.py" "$scratch/$writer" "$writer" save
  PYTHONPATH="$stage/$reader" python3 "$root/scripts/ci/check-heap-upgrade.py" "$scratch/$writer" "$reader" reject
  PYTHONPATH="$stage/$writer" python3 "$root/scripts/ci/check-heap-upgrade.py" "$scratch/$writer" "$writer" resume
done
python3 "$root/scripts/benchmark-v8-sandbox.py" --binaries "$stage" --iterations 160 \
  --summary "$stage/benchmark.md" > "$stage/kit/benchmark.json"
