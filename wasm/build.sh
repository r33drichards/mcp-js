#!/bin/sh
# Produce distinct standalone commands and self-contained Wasmer packages.
set -eu
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="$PWD/target"
release=target/wasm32-wasip1/release

package() {
    dir="target/packages/$1"
    mkdir -p "$dir/wasm/$release"
    cp ../LICENSE "$dir/"
    cp README.md ../mcp-js-runtime/THIRD_PARTY_NOTICES.txt example.rego managed.rego "$dir/wasm/"
    sed "s/mcp-js\.wasm/$2/" wasmer.toml > "$dir/wasm/wasmer.toml"
    cp "$release/$2" "$dir/wasm/$release/"
}

# Cargo names both builds after the crate. Save the socket-enabled binary
# separately, then leave the ordinary target path on portable WASI.
cargo build --locked --release --target wasm32-wasip1 --features wasix
cp "$release/mcp-js.wasm" "$release/mcp-js-wasix.wasm"
package wasix mcp-js-wasix.wasm
cargo build --locked --release --target wasm32-wasip1
package wasi mcp-js.wasm
