# Generate native UniFFI bindings

Use this guide to generate language wrappers for `Engine` and
`EmbeddedRuntime` from a local checkout. Rust applications can
[use `mcp-js-runtime` directly](../tutorials/wasm-server.md#embed-quickjs-in-rust).
For a complete executable, follow
[Link a Swift app with the static UniFFI library](../tutorials/static-uniffi.md).
To run JavaScript from Python, start with the
[public Python SDK](python-sdk.md).

## Prerequisites

- A Rust toolchain that can build the workspace.
- A C compiler for QuickJS. To build both engines, use the repository's
  V8 build environment. `nix develop` is the supported setup when Nix
  is available.
- `uniffi-bindgen` version 0.32.0:

```bash
cargo install uniffi --version 0.32.0 --locked --features cli
```

## Generate QuickJS bindings without V8

For a Linux host that needs only QuickJS, build `mcp-js-uniffi` and
generate bindings in its own workspace. From the repository root run

```bash
(
  cd mcp-js-runtime
  cargo rustc --locked --release -p mcp-js-uniffi --crate-type cdylib
  uniffi-bindgen generate --language python --no-format \
    --out-dir target/quickjs-python target/release/libmcp_js_uniffi.so
  cp target/release/libmcp_js_uniffi.so target/quickjs-python/
)
PYTHONPATH="$PWD/mcp-js-runtime/target/quickjs-python" python3 - <<'PY'
import json
import mcp_js_uniffi as js

runtime = js.EmbeddedRuntime.quickjs(js.QuickJsConfig())
print(runtime.call_tool("run_js", json.dumps({"code": "console.log(42)"})))
PY
```

Look for `42` in the first content block. This wrapper exports QuickJS as
`mcp_js_uniffi`. The remaining steps use the combined `server` wrapper.

## Use an existing archive

Extract the [kit for the target libc](../install/github-release-packages.md#python-and-static-uniffi-kits)
as `embedded/` in a matching checkout. The generator replaces the destination
directory. Give it a path dedicated to generated files.

```bash
UNIFFI_STATIC_LIB="$PWD/embedded/libmcp_v8_uniffi.a" \
  ./scripts/generate-uniffi-bindings.sh swift
```

This skips compilation. On Linux x86-64, verify the reservation in a linked
C host with the kit's archive. Run the executable on the target libc.
Use the matching musl C compiler in place of `cc` when cross-compiling.

```bash
cc scripts/ci/static-v8-probe.c embedded/libmcp_v8_uniffi.a \
  -ldl -lpthread -lm -lrt -lutil -lstdc++ -o static-probe
./static-probe
```

A zero exit status means that the linked V8 reported a full reservation
and the libc allocation check completed. See the
[static library reference](../reference/uniffi-bindings.md) for the probe
signature and [runtime limits](../reference/embedded-runtime.md) for what
the check covers.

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

Release is the default. To build both native libraries from the root of
a matching checkout on glibc, run `scripts/build-embedded.sh`. Find the
archive and shared object in `target/embedded/release/`. To generate Swift
bindings as part of the build, run the following.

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

### Install the public Python package

For `from mcp_js import Engine`, follow the
[package preparation steps](python-sdk.md#build-a-local-package) or install
the kit's `python/` directory. The generated `server.py` below is a lower-level
interface with a different import and call signature.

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
[Migrate existing heaps](embedded-runtime.md#migrate-legacy-heaps)
before switching the runtime for a persistent store.

### Call the raw Python bindings

To test the generated module separately, put the matching shared library
beside `server.py` and add that directory to `PYTHONPATH`.

```bash
UNIFFI_STATIC_LIB="$PWD/embedded/libmcp_v8_uniffi.a" \
  ./scripts/generate-uniffi-bindings.sh python
cp embedded/libmcp_v8_uniffi.so generated/uniffi/python/
export PYTHONPATH="$PWD/generated/uniffi/python"
```

Use a pure calculation to verify the engine without granting console access.

```python
import json
import server

engine = server.Engine.create_stateless(64, 2)  # MiB, seconds
try:
    assert engine.v8_sandbox_enabled()
    code = "if (6 * 7 !== 42) throw Error('bad total')"
    result = json.loads(engine.call_tool(
        "run_js", json.dumps({"code": code}), None, None,
    ))
    assert not result.get("error"), result
finally:
    engine.close()
```

Factory limits are 16–4096 MiB and 1-300 seconds. Each engine permits one V8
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

## Connect an embedded runtime to MCP

Start the [tutorial's stock service](../tutorials/wasm-server.md#2-start-the-stock-service).
Set up the [raw Python bindings](#call-the-raw-python-bindings) from a build
that includes `EmbeddedRuntime`. Run the following snippets together from
the repository root. Both engines use the same host-supplied JSON array.

```python
from pathlib import Path
import json
import server

sources = json.dumps([{
    "name": "east", "transport": "http", "url": "http://127.0.0.1:18999/mcp"
}])

def check(runtime):
    def call(name, arguments):
        result = json.loads(runtime.call_tool(name, json.dumps(arguments)))
        assert not result.get("isError"), result
        return result["content"][0]["text"]

    assert "east__search" in {tool.name for tool in runtime.list_tools()}
    assert call("east__search", {"q": "tea"}) == "12"
    code = """
        const item = await mcp.callTool("east", "search", {q: "coffee"})
        console.log(item.content[0].text)
    """
    run = json.loads(call("run_js", {"code": code}))
    assert not run.get("error") and run["output"].strip() == "30", run
```

### QuickJS with a local Rego policy

Pass policy **source** and the server list directly. The example grants
guest calls through `mcp_tools` and direct forwarding through `mcp_proxy`.
To allow scripts alone, remove the proxy rules and skip the direct lookup
and call in `check`.

```python
quick = server.EmbeddedRuntime.quickjs(server.QuickJsConfig(
    policy=Path("wasm/managed.rego").read_text(), servers=sources,
))
check(quick)
```

### V8 with host and guest grants

Give the host permission to generate execution IDs, connect to the exact
origin, discover tools, exchange messages and call `search`. Restrict
the guest to that tool.
The direct route also checks the `embedded` caller and the original tool
name. Run this example with a stateless engine.

```python
def gate(expression):
    source = "inline:js:function pre(i) { return {allow: (" + expression + ")} }"
    return {"pre": [{"url": source}]}

grants = {
    "console": gate("i.level === 0"),
    "service": gate("""
        (i.operation === 'runtime.entropy' && i.metadata.purpose === 'executionId') ||
        (i.metadata.server === 'east' && (
            (i.operation === 'mcp.connect' && i.metadata.transport === 'http'
                && i.metadata.origin === 'http://127.0.0.1:18999') ||
            ['mcp.discover', 'mcp.send', 'mcp.receive', 'mcp.proxy'].includes(i.operation) ||
            (i.operation === 'mcp.call' && i.metadata.tool === 'search')
        ))
    """),
    "mcp_tools": gate("""
        i.operation === 'mcp_call_tool' && i.server === 'east' && i.tool === 'search'
    """),
    "mcp_proxy": gate("""
        i.surface === 'mcp' && i.caller.transport === 'embedded' && i.server === 'east'
        && ['tools/list', 'tools/call'].includes(i.method)
        && (i.name == null || i.name === 'search')
    """),
}
limits = server.ExecutionLimitsBuilder().heap_memory_max_mb(64).execution_timeout_secs(5).build()
config = server.EngineConfigBuilder().limits(limits).policies_json(json.dumps(grants)).build()
engine = server.Engine.create_with_mcp(config, sources)
try:
    check(server.EmbeddedRuntime.v8(engine))
finally:
    engine.close()
```

For authenticated HTTP, use HTTPS and load `bearer_token` without the
`Bearer ` prefix from a host secret. V8 also needs `mcp.attachCredential`
in the [service grants](../concepts/mcp-client.md#service-operations).
Grant `list_servers` and `list_tools` separately if a script needs
discovery. Keep tokens out of scripts, logs and error messages.

Both checks pass silently when the direct call returns 12 and the guest
prints 30. During V8 protocol negotiation, FastMCP can log an initial
HTTP 400 for `server/discover` before accepting `initialize`. Look for
two successful `CallToolRequest` entries for each engine.

Stop the stock service with **Ctrl+C** after testing. With
`PYTHONPATH` still set, `python3 scripts/ci/check-embedded-runtimes.py`
also tests authenticated calls and denied arguments on loopback.

## Check all generated languages

Run the repository smoke check:

```bash
./scripts/check-uniffi-bindings.sh
```

The check regenerates Swift, Kotlin, Python, and Ruby bindings. It verifies
the canonical library, typed MCP request headers, and upstream MCP factory are
present in every generated surface.
