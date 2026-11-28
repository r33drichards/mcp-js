#!/usr/bin/env bash
set -euo pipefail

base=$1
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for ((attempt = 0; attempt < 60; attempt++)); do
  if curl -fsS --max-time 2 "$base/api/cli" -o "$tmp/index.json"; then break; fi
  sleep 1
done
jq -e '(.assets | length == 3 and all(.available == true))' "$tmp/index.json" >/dev/null

for platform in linux-x86_64 linux-aarch64 macos-aarch64; do
  shift
  curl -fsS --max-time 30 "$base/api/cli/$platform" -o "$tmp/download"
  cmp "$tmp/download" "$1"
  echo "Verified embedded CLI: $platform"
done
