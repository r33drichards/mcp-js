# Embedded V8 Sandbox on Linux x86-64

This opt-in build runs JavaScript, host callbacks and persistent heaps inside
the embedding process. Ordinary builds use their original allocator, snapshot
format and published V8 archive. The standalone server's worker policy is
unchanged.

## Build

Start at the repository root on x86-64 Linux with glibc. For Nix, enter
`nix develop .#v8-sandbox` first. Otherwise install a current stable Rust
toolchain, Python 3.11 or newer, Git, curl, GNU tar, patch, a C/C++ build
toolchain, pkg-config and the OpenSSL development headers. The first build
requires network access, including Chromium's toolchain downloads, and
compiles V8 from source.

```sh
python3 scripts/prepare-v8-sandbox.py
(
  cd .v8-sandbox
  cargo build --locked --release --features v8-sandbox -p mcp-v8-uniffi-python
  cargo test --locked --release --features v8-sandbox -p server \
    --lib -- embedded_v8_sandbox snapshot_content_id_tests --test-threads=1
)
```

Use `-p mcp-v8-uniffi` for the static library. Python and Node use
`.v8-sandbox/target/release/libmcp_v8_uniffi.so`. Run Cargo **inside** the
prepared workspace so it picks up the local Cargo configuration. Do not
point Cargo at a prebuilt archive or bindings from an ordinary build.

Both preparation paths use [the source manifest](../../patches/v8-sandbox.json).
Nix applies the ordered diffs with `applyPatches`. Direct preparation checks
the downloads, then applies the same diffs to clean sources. Both supply the
ICU data and Chromium Rust dependency tree missing from the published crate.
Gitiles includes request timestamps in vendor archives, so the checksum
covers a normalized tar stream. Cargo metadata must select all four local
crates and preserve every locked dependency version. Run preparation again
after changing the sources, patches or lockfile. Re-enter the Nix shell
after changing the manifest. Changing a pin clears the prepared workspace's
cached build outputs. Generated files stay under `.v8-sandbox/`.

The source build checks the Chromium Clang and Rust downloads against
`v8/DEPS`. Its GN flags disable Chromium's process-wide allocator shim.
This keeps libc in charge of memory returned by host functions such as
`realpath`. V8 still allocates ArrayBuffer data inside its sandbox.

## Check the shared library

Install `strace`, Node.js 22 or newer, npm, patchelf and binutils. The Nix
shell supplies strace, patchelf and binary tools. From the repository root,
run the following commands after the build.

```sh
cargo install uniffi --version 0.32.0 --locked --features cli
library=.v8-sandbox/target/release/libmcp_v8_uniffi.so
python3 scripts/test-python-uniffi.py --library "$library" --require-v8-sandbox
npm ci --include=dev --prefix node
bash node/scripts/build-bindgen.sh
bash node/scripts/generate.sh "$library"
npm run typecheck --prefix node
npm test --prefix node
npm run build --prefix node
bash scripts/check-no-subprocess.sh node node/tests/consumer.mjs --require-v8-sandbox
(cd .v8-sandbox && cargo test --locked --release --features v8-sandbox \
  -p server --test wasm --test wasm_stub_e2e -- --test-threads=1)
```

The Rust and Python tests query the linked V8 reservation and reject a
partially reserved sandbox. The CI job checks that the static archive
does not define host allocation functions. Tracing allows threads and fails on
child processes. The Node consumer also exercises asynchronous host callbacks.
Pass `--require-v8-sandbox` when testing the patched library to check that
a full oversized array fill returns `RangeError` immediately. Both builds
test the buffer limit and verify that a partial fill still works.
The WebAssembly integration suite builds the server separately for its stdio
tests. The [CI workflow](../../.github/workflows/embedded-v8-sandbox.yml)
retains the checked opt-in library and benchmark report on manual dispatch.

## Budgets and snapshot compatibility

Each isolate uses the configured heap limit, with the existing 16 MiB floor,
as a separate ArrayBuffer budget. Fixed buffers charge their byte length.
Resizable buffers reserve their maximum byte length, including when the
initial length is zero. The charge lasts until the final backing-store
reference is released. Rust-owned bytes are copied into V8-owned storage.
Budget refusal can be handled as an error and the host can continue.

The patched V8 rejects a full fill of an oversized, empty sparse array with
a `RangeError` before entering the generic property loop. This covers the
structural allocation reported by Daybreak. Tests exercise the reported
expression and a later call through the same embedded engine. Partial fills
remain valid. Other fatal V8 errors can still terminate the process.

The V8 Sandbox mitigates some forms of memory corruption. Fatal V8 errors
can still end the host process. The ArrayBuffer budget excludes WebAssembly
linear memory and temporary snapshot copies. It cannot bound total RSS.

Sandbox heaps include a build profile and a little-endian 64-bit restore
charge inside the existing checksummed, content-addressed payload. The
serializer counts each backing store once even if several views share it.
The profile includes the format version, V8 version, sandbox and pointer
compression settings, ordered extensions and a digest of their ops. Bump
the profile format when changing the snapshot ABI or Deno sidecar layout.

Restore checks the profile and budget before the V8 deserializer runs.
A rejected restore leaves the original heap available under its existing ID.
Use the default build to reopen legacy heaps. Use the matching sandbox build
to reopen sandbox heaps. Treat the backing store as trusted storage. The
checksum detects corruption and does not authenticate arbitrary input.

## Measure overhead

Run `python3 scripts/benchmark-v8-sandbox.py > benchmark.json` at the root.
The script launches separate processes for each runtime and workload. It
records per-cycle latency and resident memory after warmup, peak RSS,
and the difference between the two builds. The transfer measurement times
Deno's conversion of an owned byte vector. Its delta includes allocator and
pointer compression effects. The snapshot measurement checks the typed
array each time it restores and resaves the heap. Use `--bytes` and
`--iterations` to vary the workload. No benchmark changes the default.

### Linux x86-64 measurements

These runs used 1 MiB of data, a 128 MiB isolate budget, Rust 1.96 in the
dev profile without debug info, and optimized V8 15.2.124.1-rusty in both
builds. Each row comes from a separate process with three warmup cycles.
RSS growth is the last sample minus the sample after warmup. The 20-cycle
and 160-cycle runs are independent.

| Workload | Cycles | Build | Median latency | Peak RSS | RSS growth |
| --- | ---: | --- | ---: | ---: | ---: |
| Transfer | 20 | Default | 6.74 µs | 63.8 MiB | 20.3 MiB |
| Transfer | 20 | Sandbox | 3,182 µs | 64.7 MiB | 20.2 MiB |
| Transfer | 160 | Default | 5.10 µs | 141.3 MiB | 97.9 MiB |
| Transfer | 160 | Sandbox | 542 µs | 150.7 MiB | 98.0 MiB |
| Restore and resave | 20 | Default | 180 ms | 68.9 MiB | 0.3 MiB |
| Restore and resave | 20 | Sandbox | 159 ms | 66.7 MiB | 1.0 MiB |
| Restore and resave | 160 | Default | 407 ms | 115.3 MiB | 49.7 MiB |
| Restore and resave | 160 | Sandbox | 344 ms | 101.6 MiB | 18.3 MiB |

The sandbox added about 537 µs per 1 MiB transfer in the longer run.
The shorter run showed a much larger penalty. Neither workload forces
garbage collection between samples. During the 160 snapshot cycles,
median latency rose from 178 to 572 ms for the first and last 20 cycles
in the default build and from 166 to 529 ms in the sandbox build.
Both builds showed RSS growth. These measurements alone cannot establish
a leak or predict release performance. Investigate the growth and repeat
with release builds before considering a default change.
