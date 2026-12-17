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

package_wasm() {
  local name=$1 module="target/wasm32-wasip1/release/$2"
  local files=(
    LICENSE wasm/README.md wasm/THIRD_PARTY_NOTICES.txt
    wasm/example.rego wasm/managed.rego wasm/wasmer.toml "wasm/$module"
  )
  local file
  for file in "${files[@]}"; do
    if [[ ! -s "$dist/$name/$file" ]]; then
      echo "Missing expected release artifact: $name/$file" >&2
      return 1
    fi
  done
  grep -Fxq "source = \"$module\"" "$dist/$name/wasm/wasmer.toml" || {
    echo "Expected $name manifest to reference $module" >&2
    return 1
  }
  # download-artifact has unpacked the Actions ZIP. Keep LICENSE and wasm/
  # at the archive root so the release and CI downloads extract identically.
  (cd "$dist/$name" && zip -Xq -MM - "${files[@]}") > "$out/$name.zip"
  unzip -tq "$out/$name.zip"
  (cd "$out" && sha256sum "$name.zip" > "$name.zip.sha256")
}

for name in mcp-v8-cli-linux-x86_64 mcp-v8-cli-linux-arm64 mcp-v8-cli-macos-arm64; do
  copy_binary "$name" mcp-v8-cli
done
for name in mcp-v8-linux mcp-v8-linux-arm64 mcp-v8-macos-arm64; do
  copy_binary "$name" server
done
package_wasm mcp-js-wasi mcp-js.wasm
package_wasm mcp-js-wasix mcp-js-wasix.wasm
jq -e 'has("openapi") and (.paths | type == "object")' "$openapi" >/dev/null
cp "$openapi" "$out/openapi.json"
ls -lh "$out"
