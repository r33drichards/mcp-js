# Embedded V8 on Linux x86-64

The Python, Node and static UniFFI builds default to the patched V8 Sandbox
on Linux x86-64 with glibc or musl. The library runs JavaScript, callbacks and
heap restore in the embedding process. Creating an engine requires a full
sandbox reservation. The Node method `engine.v8SandboxEnabled()`, the
Python method `engine.v8_sandbox_enabled()` and the C function
`bool mcp_js_v8_sandbox_enabled(void)` query the initialized runtime.

**Keep a process boundary if untrusted JavaScript must never terminate the
host.** V8's sandbox mitigates some forms of memory corruption. The targeted
Daybreak guard rejects a full fill of an oversized empty sparse array with a
`RangeError` and allows partial fills. Other fatal V8 conditions can still
end the process. The standalone server keeps its worker policy and upstream
V8 build. Its archive and a plain `server` dependency have no such guarantee.

## Choose an artifact

Use the [Node SDK](../../node/README.md) for npm installations. Its platform
dependencies select the host libc. For Python, native linking or rebuilding
the embedding crates, select the kit from the same GitHub release as the
source or language bindings.

| Host | GitHub release asset |
| --- | --- |
| Linux x86-64 glibc | `mcp-js-embedded-x86_64-unknown-linux-gnu.tar.gz` |
| Linux x86-64 musl (Alpine) | `mcp-js-embedded-x86_64-unknown-linux-musl.tar.gz` |

Download the asset and its `.sha256` file from the trusted release. For
example, on glibc, run the following in the download directory.

```sh
kit=mcp-js-embedded-x86_64-unknown-linux-gnu.tar.gz
sha256sum -c "$kit.sha256"
mkdir embedded
tar -xzf "$kit" -C embedded
PYTHONPATH="$PWD/embedded/python" python3 -c \
  'from mcp_js import Engine; print(Engine().run_js("6 * 7").ok)'
```

The kit includes a ready-to-import Python package, `libmcp_v8_uniffi.so`,
`libmcp_v8_uniffi.a`, the patched `librusty_v8.a`, its generated
`src_binding.rs`, the patched Rust sources, `v8.json` and `benchmark.json`.
Python 3.10+ can import directly or install the extracted `python/` directory.
The static library includes V8. See the [C link test](../../scripts/ci/stage-embedded.sh)
for native dependencies. Both the extension and a dynamically linked host
need the matching libc and compiler runtimes. On Alpine install `libstdc++`
(which pulls in `libgcc`) and use native musl Python and Node. The x86-64
musl loader is `/lib/ld-musl-x86_64.so.1`. Do not mix libraries across libc
families, load two different V8 builds from these kits in one process, or
reuse a binding file with another archive.

Other targets fail the default build. No sandboxed SDK is published for
other architectures, macOS or Windows. An explicit compatibility build can
work where matching upstream V8 artifacts are available. It lacks both the
V8 Sandbox and this guard.

## Upgrade existing heaps

1. Stop writers. Back up the content-addressed heap store, session metadata,
   application configuration and **the exact original runtime and bindings**.
   Keep a rollback copy. Test the upgrade against a copy in a separate directory.
2. Open legacy IDs in a separate process with the original build, extension
   configuration and policies. If rebuilding that release, use its own
   instructions. On this revision the explicit command is
   `scripts/build-embedded.sh --legacy-v8` (Cargo flags
   `--no-default-features --features legacy-v8`). Its default output goes
   to `target/legacy-v8`. The version and extension layout must still match.
   Only use trusted workloads during recovery.
3. Export application state in a portable format. For example, in the old
   engine run `console.log(JSON.stringify({counter: globalThis.counter}))`
   with the old `heap` ID and a permitted console. Validate the captured data
   in the host. Export typed arrays as bytes with their element type and
   length. Recreate functions, closures and native resources from trusted
   application code. There is no general binary heap converter.
4. Initialize a fresh store and session with the default library. Pass the
   validated data as JSON and recreate the values. Save, reopen the new ID
   and check the state before switching readers and writers. To roll back,
   reopen the backup with its original runtime. Keep any newer writes
   separately until reconciled.

A sandbox heap records its ABI profile and restore charge inside the
checksummed, content-addressed payload. The profile covers V8, pointer
compression, the sandbox, extension order and an op digest. Different
profiles, legacy heaps and insufficient budgets are rejected before V8
deserialization. The original ID and bytes remain usable with the matching
runtime and budget. The checksum detects corruption. It does not authenticate
an untrusted store. Never strip a header or change a profile to force restore.

## Build the libraries

From a matching checkout, use stable Rust, Python 3.11+, Git, a C/C++
toolchain, pkg-config, GNU tar, patch and curl. The build driver selects the
patched Cargo workspace and defaults to release mode. From the repository
root, use an extracted kit to avoid compiling V8.

```sh
MCP_JS_V8_BUNDLE=/absolute/path/to/embedded scripts/build-embedded.sh
```

The driver checks the target, source pins and hashes of the archive, Rust
bindings and source bundle. A mismatch stops the build. The kit comes from
a trusted release, and its metadata is for consistency checks. Cargo still
needs the locked application dependencies. To compile V8 from source on a
glibc x86-64 host instead, omit the bundle.

```sh
nix develop .#v8-sandbox --command bash scripts/build-embedded.sh
TARGET=x86_64-unknown-linux-musl nix develop .#musl-sdk --command bash scripts/build-embedded.sh
```

On a non-Nix host, invoke the same script directly. Cross-building requires
the Rust musl target, a musl C/C++ linker and archiver, dynamic CRT linkage
(`-C target-feature=-crt-static`) and `RUSTY_V8_MUSL_SYSROOT` with musl
and Linux kernel headers under `usr/include`. Chromium's host tools and
snapshot generator run on glibc. GN targets musl and bindgen uses that same
sysroot. A native Alpine build can consume the matching kit.

The default output is `target/embedded/release/`, or
`target/embedded/x86_64-unknown-linux-musl/release/` when targeting musl.
An explicit `TARGET` adds its triple to the output path. Keep
`CARGO_TARGET_DIR` separate for legacy builds. Raw Cargo at the checkout
root uses the standalone dependency graph and cannot build the default
embedding crates. Use the driver, or run Cargo inside `.v8-sandbox` for a
source build or `.v8-bundle` for a kit build. For direct Rust use, select
`server` with `--features v8-sandbox` inside that workspace.

A cold build downloads the [pinned inputs](../../patches/v8-sandbox.json),
including the ICU data and Chromium Rust dependencies omitted from the
published V8 crate. The Nix source shell and the direct preparation script
apply the same ordered patches. Chromium's compiler downloads are checked
against `v8/DEPS`. The allocator shim stays disabled so libc continues to
own host allocations. The driver reuses unchanged inputs. Rerun
`python3 scripts/prepare-v8-sandbox.py --target TRIPLE` to refresh sources
after editing generated files. Use separate checkouts for concurrent targets.

## Verify and measure

An isolate's ArrayBuffer budget equals its heap limit with a 16 MiB floor.
Fixed buffers charge their length and resizable buffers reserve their
maximum. Aliases share one charge until the last reference is gone.
Rust-owned input bytes are copied into V8-owned storage. WebAssembly linear
memory and temporary snapshot copies are outside this budget. Total process
RSS can be higher.

The [linked checks](../../.github/workflows/embedded-v8-sandbox.yml) use
the same [build action](../../.github/actions/build-embedded-library/action.yml)
as the [SDK release workflow](../../.github/workflows/npm-publish.yml).
They check the static link, shared library and installed Node package on
their respective hosts, including Alpine. They exercise native callbacks,
buffer refusal, the exact Daybreak expression followed by successful calls,
partial fills, typed-array restore and recovery of an unchanged heap after
a rejected cross-profile restore. The Node.js consumer verifies a full V8
sandbox reservation before testing the full sparse-array fill.

Use these commands for local glibc checks after the source build.

```sh
cargo install uniffi --version 0.32.0 --locked --features cli
python3 scripts/test-python-uniffi.py --require-v8-sandbox \
  --library target/embedded/release/libmcp_v8_uniffi.so
(cd .v8-sandbox && CARGO_TARGET_DIR="$PWD/../target/embedded" cargo test --locked \
  --release --features v8-sandbox -p server --lib -- embedded_v8_sandbox \
  snapshot_profile snapshot_content_id_tests --test-threads=1)
python3 scripts/benchmark-v8-sandbox.py --iterations 160 > benchmark.json
```

Use `strace` for the traced smoke test. The release benchmark starts a
fresh process for each build and workload, warms up three times and records
160 samples with 1 MiB of data and a 128 MiB isolate budget. The transfer
timer covers Deno's conversion of a Rust-owned vector. The snapshot timer
covers validation, restore, mutation and resave. Each cycle checks the bytes.
RSS growth is the last sample minus the post-warmup sample. Peak RSS
includes startup. Neither workload forces GC between cycles.

Review the two targets separately. Each kit's `benchmark.json` records all
samples and the sandbox minus legacy differences for median latency, peak
RSS and RSS growth. The job summary shows both builds side by side. Record
the accepted overhead in the release review. There is no automatic
performance cutoff. Incorrect results, a missing sandbox or a mismatched
baseline fail verification.

### Release measurements for #468

We ran the comparison three times per target after compilation finished.
Each run used the 160 cycles described above, V8 `15.2.124.1-rusty` and
Rust 1.100.1 in release mode. The x86-64 host had a Xeon Platinum 8573C,
a four-CPU quota and 16 GiB of memory. The glibc binaries ran on Debian 13
with glibc 2.41. The musl binaries ran in Alpine 3.23 under Docker.

Each arrow goes from legacy to sandbox. Each number is the median of the
three run results for that build. The range shows the smallest and largest
change in median latency observed in a paired run. All times are per cycle.

| Target | Workload | Median latency (ms) | Change across runs (ms) | Peak RSS (MiB) | RSS growth (MiB) |
| --- | --- | ---: | ---: | ---: | ---: |
| glibc | 1 MiB transfer | 0.0066 → 2.651 | +0.75 to +2.81 | 128.86 → 127.02 | 97.55 → 34.39 |
| musl | 1 MiB transfer | 0.0061 → 0.699 | +0.62 to +0.99 | 135.98 → 135.09 | 97.73 → 34.39 |
| glibc | Snapshot cycle | 180.77 → 165.84 | −21.33 to +1.46 | 94.85 → 83.66 | 27.70 → 19.40 |
| musl | Snapshot cycle | 191.13 → 186.76 | −26.22 to −2.83 | 93.55 → 85.00 | 17.55 → 12.09 |

The largest cost was copying Rust-owned bytes into the sandbox. For a
transfer-heavy application, measure its actual buffer sizes and call rate
before rollout. The glibc transfer results varied substantially even on the
same host. These measurements include allocation and runtime differences.

Both builds slowed as they repeatedly restored and saved the same heap.
On glibc the first and last 20 cycles had median latencies of 71 and 300 ms
for legacy and 65 and 275 ms for the sandbox. On musl they were 78 and
306 ms for legacy and 74 and 296 ms for the sandbox. The lower peak RSS
observed here does not establish a process memory limit. Review these
measurements alongside the release's own `benchmark.json` on each target.
