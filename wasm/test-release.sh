#!/usr/bin/env bash
# Exercise release assembly with the packages from ./build.sh and stand-ins
# for the unrelated native builds. Nothing here requires a tag or credentials.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
dist="$tmp/dist"

stub_native() {
  local binary=$1 name
  shift
  for name in "$@"; do
    mkdir -p "$dist/$name"
    echo "$name" > "$dist/$name/$binary"
  done
}

stub_native mcp-v8-cli mcp-v8-cli-{linux-x86_64,linux-arm64,macos-arm64}
stub_native server mcp-v8-{linux,linux-arm64,macos-arm64}
for profile in wasi wasix; do
  cp -R "target/packages/$profile" "$dist/mcp-js-$profile"
done

assemble() {
  bash ../scripts/assemble-rust-release.sh "$dist" ../mcp-v8-client/openapi.json
}

assemble
for name in mcp-js-wasi mcp-js-wasix; do
  (cd "$dist/final" && sha256sum -c "$name.zip.sha256")
  unzip -q "$dist/final/$name.zip" -d "$tmp/$name"
  diff -r "$dist/$name" "$tmp/$name"
  wasmer package build --check "$tmp/$name/wasm"
  echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"console.log(6 * 7)"}}}' |
    wasmer run -e stdio "$tmp/$name/wasm" |
    jq -e '.result.content[0].text | fromjson |
      (.execution_id | test("^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"))
      and (del(.execution_id) == {"output":"42"})' >/dev/null
done

expect_failure() {
  mv "$dist/final" "$(mktemp -d "$tmp/previous.XXXXXX")/"
  if assemble >"$tmp/log" 2>&1; then
    echo "Assembly should have failed with: $1" >&2
    exit 1
  fi
  grep -F "$1" "$tmp/log"
}

cp "$dist/mcp-js-wasi/wasm/wasmer.toml" "$dist/mcp-js-wasix/wasm/wasmer.toml"
expect_failure 'Expected mcp-js-wasix manifest'
cp target/packages/wasix/wasm/wasmer.toml "$dist/mcp-js-wasix/wasm/wasmer.toml"
: > "$dist/mcp-js-wasi/wasm/managed.rego"
expect_failure 'Missing expected release artifact: mcp-js-wasi/wasm/managed.rego'
