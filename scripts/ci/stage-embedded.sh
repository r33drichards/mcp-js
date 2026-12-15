#!/usr/bin/env bash
# Stage host-native verification binaries separately from the release payload.
set -euo pipefail
target="$1"
root="$PWD"
stage="$root/target/check-embedded"
kit="$stage/kit"
mkdir -p "$stage"/{legacy,sandbox} "$kit/python/mcp_js"
cp target/v8-kit/{v8.json,librusty_v8.a,src_binding.rs,rust-sources.tar.gz} "$kit/"
cp LICENSE "$kit/"
nm -g --defined-only "$kit/librusty_v8.a" > "$stage/v8-symbols"
if grep -E ' [TW] (malloc|free|calloc|realloc)$' "$stage/v8-symbols"; then
  echo "Embedded V8 must not replace the host allocator" >&2
  exit 1
fi

cross=()
suffix=release
cc=cc
if [[ "$target" == *-musl ]]; then
  cross+=(--target "$target")
  suffix="$target/release"
  cc="$CC_x86_64_unknown_linux_musl"
fi
export CARGO_TARGET_DIR="$root/target/python-uniffi"
release="$CARGO_TARGET_DIR/$suffix"
cp "$release"/libmcp_v8_uniffi.{so,a} "$kit/"
patchelf --remove-rpath "$kit/libmcp_v8_uniffi.so"
# Resolve the reservation through the actual static archive, including the
# linker and the native libraries a downstream C host will use.
"$cc" scripts/ci/static-v8-probe.c "$kit/libmcp_v8_uniffi.a" \
  -ldl -lpthread -lm -lrt -lutil -lstdc++ -o "$stage/static-probe"
python3 scripts/prepare-python-package.py --library "$kit/libmcp_v8_uniffi.so"
cp python/{LICENSE,README.md,setup.py,pyproject.toml} "$kit/python/"
cp python/mcp_js/{__init__.py,_bindings.py,libmcp_v8_uniffi.so} "$kit/python/mcp_js/"
cp "$kit/python/mcp_js/_bindings.py" "$stage/sandbox/server.py"
cp "$kit/libmcp_v8_uniffi.so" "$stage/sandbox/"
(
  cd .v8-bundle
  cargo test --locked --release -p server --features v8-sandbox --lib --no-run \
    --message-format=json > "$stage/tests.jsonl"
  test_binary="$(jq -r 'select(.reason=="compiler-artifact" and .target.name=="server" and .profile.test) | .executable' "$stage/tests.jsonl")"
  cp "$test_binary" "$stage/rust-tests"
  cargo build --locked --release -p server --features v8-sandbox --example v8_sandbox_bench
  cp "$release/examples/v8_sandbox_bench" "$stage/sandbox-bench"
)

# The upstream archive and snapshots belong only to this comparison. Never
# link them into the kit, even if both builds use the same V8 version number.
export CARGO_TARGET_DIR="$root/target/legacy-v8"
legacy="$CARGO_TARGET_DIR/$suffix"
if [[ "$target" == *-musl ]]; then
  export RUSTY_V8_ARCHIVE="$LEGACY_V8_ARCHIVE"
  export RUSTY_V8_SRC_BINDING_PATH="$LEGACY_V8_SRC_BINDING_PATH"
fi
cargo build --locked --release "${cross[@]}" -p mcp-v8-uniffi-python \
  --no-default-features --features legacy-v8
cargo build --locked --release "${cross[@]}" -p server --features legacy-v8 --example v8_sandbox_bench
cp "$legacy/examples/v8_sandbox_bench" "$stage/legacy-bench"
cp "$legacy/libmcp_v8_uniffi.so" "$stage/legacy/"
uniffi-bindgen generate --language python --out-dir "$stage/legacy" --no-format "$stage/legacy/libmcp_v8_uniffi.so"
patchelf --remove-rpath "$stage/legacy/libmcp_v8_uniffi.so"
if [[ "$target" == *-musl ]]; then
  for exe in "$stage"/{static-probe,rust-tests,legacy-bench,sandbox-bench}; do
    patchelf --remove-rpath --set-interpreter /lib/ld-musl-x86_64.so.1 "$exe"
  done
fi
