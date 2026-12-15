# Generate native UniFFI bindings

Use this guide to generate language wrappers for the canonical `Engine`
API from a local checkout.

## Prerequisites

- A Rust toolchain that can build the workspace.
- The repository's V8 build environment. `nix develop` is the supported setup
  when Nix is available.
- `uniffi-bindgen` version 0.32.0:

```bash
cargo install uniffi --version 0.32.0 --locked --features cli
```

## Generate Swift bindings

From the repository root, run:

```bash
./scripts/generate-uniffi-bindings.sh swift
```

The script builds `mcp-v8-uniffi` as a static library and writes generated
sources beneath `generated/uniffi/swift/`.

To choose a different output directory:

```bash
./scripts/generate-uniffi-bindings.sh swift /tmp/mcp-v8-swift
```

## Generate another language

The generator accepts the languages supported by UniFFI 0.32.0:

```bash
./scripts/generate-uniffi-bindings.sh kotlin
./scripts/generate-uniffi-bindings.sh python
./scripts/generate-uniffi-bindings.sh ruby
```

Generating wrappers does not by itself produce a loadable shared library for
Kotlin, Python, or Ruby. Check the [native bindings reference](../reference/uniffi-bindings.md)
before packaging those targets.

## Build a release artifact

Set `PROFILE=release`:

```bash
PROFILE=release ./scripts/generate-uniffi-bindings.sh swift
```

To cross-compile for Linux x64 musl on a Linux x64 glibc host, run
`TARGET=x86_64-unknown-linux-musl nix develop .#musl-sdk --command bash scripts/generate-uniffi-bindings.sh swift`.
Set `MCP_JS_V8_BUNDLE` to the matching extracted release kit to skip the V8
source build. Other targets fail by default. The explicit
`scripts/build-embedded.sh --legacy-v8` compatibility path has no V8 Sandbox
or sparse-fill guard.

## Verify the exported surface

### Import the Python library

The public Python package exposes `from mcp_js import Engine`:

```python
from mcp_js import Engine

with Engine(memory_mb=64, timeout_secs=2) as engine:
    result = engine.run_js("console.log(6 * 7)")
    print(result.output)
```

This executes in-process, without shell commands or a running server. After
building the native library, prepare and install the package once:

```bash
scripts/build-embedded.sh
python scripts/prepare-python-package.py \
  --library target/embedded/release/libmcp_v8_uniffi.so
uv pip install ./python
```

The preparation command is build tooling, not part of your application.
Installed packages bundle the native library and generated private bindings.
See `python/README.md` in the repository for wheel packaging and result semantics.

### Run the Python smoke test locally

The Linux x64 shared and static libraries use the embedded V8 Sandbox by
default. Engine creation requires the full reservation. Install the pinned
UniFFI generator above and run the following on glibc.

```bash
nix develop --command python3 scripts/test-python-uniffi.py
```

The runner builds the default library, generates Python bindings and checks
the linked sandbox. Use `--library PATH` to test an existing library.
Add `--require-v8-sandbox` for a subprocess trace with `strace`.
The [embedded build and upgrade guide](https://github.com/r33drichards/mcp-js/blob/main/docs/embedded-v8-sandbox/README.md)
covers both release kits, support limits and migration. Back up old heaps
and keep the matching legacy build to export their state. New libraries
reject incompatible heaps without changing the stored bytes. A process
boundary is still necessary for isolation from fatal V8 errors.

With generated bindings on `PYTHONPATH`, synchronous embedding looks like:

```python
import json
import server

engine = server.Engine.create_stateless(64, 2)  # heap MB, default timeout seconds
try:
    result = json.loads(engine.call_tool(
        "run_js", json.dumps({"code": "console.log(6 * 7)"}), None, None,
    ))
    assert "42" in result["output"]
finally:
    engine.close()
```

Factory limits are 16-4096 MB and 1-300 seconds. Each engine permits one V8
execution at a time. Network, filesystem, subprocess, and external module
capabilities are disabled by default. Its execution database is temporary.
The synchronous methods own a Tokio runtime and do not require Python asyncio.
Close the engine explicitly; dropping the last reference releases its runtime
without blocking a Tokio worker. Per-call execution options retain the existing
`run_js` semantics; factory limits are defaults, not a security boundary against
the embedding Python application.

### Builder-assembled engine configuration

`Engine.create(config)` is the general constructor. `EngineConfig` and its
nested records (`ExecutionLimits`, `FilesystemAccess`, `BlobStore`) derive a
UniFFI builder: each generated language gets a `<Record>Builder` object with
chainable setters and a `build()` that fails with
`RuntimeError::MissingRequiredField { record_type, field }` for the first
unset required field. Limits are required; hook-gated filesystem access and
heap persistence are optional, while filesystem snapshot storage requires a
validated nonempty filesystem policy. Blob stores use directory or S3 backends
under an optional `data_dir`. `create_stateless` and `create_with_filesystem`
are conveniences over `create`.

### Host filesystem access from native callers

`Engine.create_with_filesystem(heap_mb, timeout_secs, filesystem_json)` builds
an engine whose only extra capability is hook/policy-gated host filesystem
access. `filesystem_json` is the `filesystem` entry of `--policies-json`
(`policies`, `pre`, `stack`), interpreted exactly as the server interprets it.
Guest code gets `fs.*`; the same engine also exports typed native methods
(`fs_read_file`, `fs_read_file_range`, `fs_read_text_file`, `fs_write_file`,
`fs_append_file`, `fs_stat`, `fs_lstat`, `fs_read_dir`, `fs_read_link`,
`fs_canonical_path`, `fs_make_dir`, `fs_remove`, `fs_rename`, `fs_exists`) that run through the same hook chain
and backend as the guest ops, so a pre hook rewrite or denial applies to both.
Bytes cross the boundary as `bytes`, never as JSON text, and failures are
`RuntimeError::FileSystem { kind, message }`. See `node/README.md` for the
Node.js shape of this API and `node/tests/filesystem.test.ts` for the
guest/native parity checks CI runs.

### Check all generated languages

Run the repository smoke check:

```bash
./scripts/check-uniffi-bindings.sh
```

The check regenerates Swift, Kotlin, Python, and Ruby bindings. It verifies
the canonical library, typed MCP request headers, and upstream MCP factory are
present in every generated surface.
