#!/usr/bin/env bash
set -euo pipefail

dist=$1
openapi=$2
out="$dist/final"
mkdir "$out"

copy_binary() {
  local name=$1 input=$2
  if [[ ! -s "$dist/$name/$input" ]]; then
    echo "Missing expected release artifact: $name/$input" >&2
    return 1
  fi
  cp "$dist/$name/$input" "$out/$name"
  gzip -n -c "$out/$name" > "$out/$name.gz"
  gzip -t "$out/$name.gz"
}

for name in mcp-v8-cli-linux-x86_64 mcp-v8-cli-linux-arm64 mcp-v8-cli-macos-arm64; do
  copy_binary "$name" mcp-v8-cli
done
for name in mcp-v8-linux mcp-v8-linux-arm64 mcp-v8-macos-arm64; do
  copy_binary "$name" server
done
jq -e 'has("openapi") and (.paths | type == "object")' "$openapi" >/dev/null
cp "$openapi" "$out/openapi.json"
ls -lh "$out"
