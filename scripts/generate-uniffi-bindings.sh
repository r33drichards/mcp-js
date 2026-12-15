#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage: scripts/generate-uniffi-bindings.sh <swift|kotlin|python|ruby> [output-dir]

Environment:
  PROFILE           Cargo profile to build (default: release)
  TARGET            Optional Rust target triple
  CARGO_TARGET_DIR  Optional Cargo target directory
  MCP_JS_V8_BUNDLE  Optional directory containing the extracted target kit
  UNIFFI_STATIC_LIB Existing verified static library (skip the build)
USAGE
}

language="${1:-}"
if [[ -z "$language" ]]; then
  usage >&2
  exit 2
fi

case "$language" in
  swift|kotlin|python|ruby) ;;
  *)
    echo "Unsupported UniFFI language: $language" >&2
    usage >&2
    exit 2
    ;;
esac

if ! command -v uniffi-bindgen >/dev/null 2>&1; then
  echo "uniffi-bindgen is required; install UniFFI 0.32.0 with the cli feature" >&2
  exit 1
fi

uniffi_version="$(uniffi-bindgen --version)"
if [[ "$uniffi_version" != "uniffi-bindgen 0.32.0" ]]; then
  echo "Expected uniffi-bindgen 0.32.0, found: $uniffi_version" >&2
  exit 1
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
profile="${PROFILE:-release}"
out_dir="${2:-$repo_root/generated/uniffi/$language}"
target_dir="${CARGO_TARGET_DIR:-$repo_root/target/embedded}"
target="${TARGET:-${CARGO_BUILD_TARGET:-}}"
if [[ -z "$target" && "$(rustc -vV)" == *"host: x86_64-unknown-linux-musl"* ]]; then
  target=x86_64-unknown-linux-musl
fi
library="${UNIFFI_STATIC_LIB:-$target_dir/${target:+$target/}$profile/libmcp_v8_uniffi.a}"
if [[ -z "${UNIFFI_STATIC_LIB:-}" ]]; then
  bash "$repo_root/scripts/build-embedded.sh"
fi

if [[ ! -f "$library" ]]; then
  echo "Expected static library was not produced: $library" >&2
  exit 1
fi

rm -rf "$out_dir"
mkdir -p "$out_dir"
# UniFFI runs cargo metadata from its working directory. Preserve the caller's
# paths before switching to the workspace that defines the interface.
out_dir="$(realpath "$out_dir")"
library="$(realpath "$library")"
cd "$repo_root"
uniffi-bindgen generate \
  --language "$language" \
  --out-dir "$out_dir" \
  --no-format \
  "$library"

echo "Generated $language bindings in $out_dir"
