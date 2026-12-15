#!/usr/bin/env bash
# Build the shared and static libraries with the same Rust and V8 inputs.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
host="$(rustc -vV | sed -n 's/^host: //p')"
target="${TARGET:-${CARGO_BUILD_TARGET:-$host}}"
profile="${PROFILE:-release}"
args=(build --locked -p mcp-v8-uniffi -p mcp-v8-uniffi-python)
if [[ "$profile" != debug ]]; then
  args+=(--profile "$profile")
fi
if [[ -n "${TARGET:-}" || -n "${CARGO_BUILD_TARGET:-}" || "$target" == *-musl ]]; then
  args+=(--target "$target")
fi

if [[ $# == 1 && $1 == --legacy-v8 ]]; then
  echo "Building legacy-v8 for heap recovery without the V8 Sandbox or sparse-fill guard" >&2
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target/legacy-v8}"
  unset V8_FROM_SOURCE
  # This build runs outside the prepared workspace, so it doesn't inherit
  # the dynamic CRT setting needed for a musl cdylib.
  if [[ "$target" == x86_64-unknown-linux-musl ]]; then
    export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS:--C target-feature=-crt-static}"
  fi
  if [[ "$target" == *-musl && -n "${LEGACY_V8_ARCHIVE:-}" ]]; then
    export RUSTY_V8_ARCHIVE="$LEGACY_V8_ARCHIVE"
    export RUSTY_V8_SRC_BINDING_PATH="$LEGACY_V8_SRC_BINDING_PATH"
  fi
  cd "$root"
  exec cargo "${args[@]}" --no-default-features --features legacy-v8
elif [[ $# != 0 ]]; then
  echo "Usage: scripts/build-embedded.sh [--legacy-v8]" >&2
  exit 2
fi

case "$target" in
  x86_64-unknown-linux-gnu|x86_64-unknown-linux-musl) ;;
  *) echo "Unsupported embedded sandbox target $target. Use --legacy-v8 only for compatibility." >&2
     exit 2 ;;
esac

prepare=(--target "$target" --reuse)
workspace="$root/.v8-sandbox"
if [[ -n "${MCP_JS_V8_BUNDLE:-}" ]]; then
  prepare+=(--bundle "$MCP_JS_V8_BUNDLE")
  workspace="$root/.v8-bundle"
elif [[ "$host" != x86_64-unknown-linux-gnu ]]; then
  echo "Building Chromium tools requires an x86-64 glibc host. Set MCP_JS_V8_BUNDLE to the extracted $target kit." >&2
  exit 2
elif [[ "$target" == *-musl ]]; then
  : "${RUSTY_V8_MUSL_SYSROOT:?Use nix develop .#musl-sdk or provide a musl sysroot}"
  for header in stdlib.h linux/types.h asm/types.h; do
    test -r "$RUSTY_V8_MUSL_SYSROOT/usr/include/$header" || {
      echo "Missing musl sysroot header $header" >&2
      exit 2
    }
  done
fi
# Never inherit a server archive, binding override or extra GN flags.
unset RUSTY_V8_ARCHIVE RUSTY_V8_SRC_BINDING_PATH RUSTY_V8_SRC_BINDING_URL \
  RUSTY_V8_ARCHIVE_SHA256 RUSTY_V8_SKIP_DOWNLOAD CLANG_BASE_PATH DISABLE_CLANG \
  EXTRA_GN_ARGS GN_ARGS V8_FROM_SOURCE V8_FORCE_DEBUG DENO_TRYBUILD DOCS_RS
export CARGO_TARGET_DIR="$(realpath -m "${CARGO_TARGET_DIR:-$root/target/embedded}")"
python3 "$root/scripts/prepare-v8-sandbox.py" "${prepare[@]}"
cd "$workspace"
exec cargo "${args[@]}"
