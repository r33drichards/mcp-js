#!/usr/bin/env bash
set -euo pipefail

# r33drichards/pi#13 adds SEP-2640 to Pi 1.0.1. Never switch an existing checkout.
revision=2a485a0cef90d9ac4c23c48a092f4c11b0bcb463
dir="${PI_CHECKOUT:-pi-checkout}"
if [[ ! -e "$dir" ]]; then
  git init -q "$dir"
  git -C "$dir" fetch --depth=1 https://github.com/r33drichards/pi.git "$revision"
  git -C "$dir" checkout --detach FETCH_HEAD
fi
if [[ "$(git -C "$dir" rev-parse HEAD)" != "$revision" ]]; then
  echo "Set PI_CHECKOUT to a fresh directory or a checkout at $revision." >&2
  exit 1
fi

cd "$dir"
npm ci --ignore-scripts --no-audit --no-fund

# Source checkouts omit the generated model catalog. Use the matching release
# data so this test doesn't need to query live provider catalogs during setup.
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
archive=$(npm pack --ignore-scripts --silent --pack-destination "$tmp" @earendil-works/pi-ai@1.0.1)
echo "8a9e69b1309cf93405d87729fa123c8b11c6be7c646b16f34f8bef7b792f9138  $tmp/$archive" | sha256sum --check
tar -xzf "$tmp/$archive" -C packages/ai/src --strip-components=2 package/dist/providers/data
npm run check:model-data --prefix packages/ai
