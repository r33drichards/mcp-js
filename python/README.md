# mcp-js Python library

Set `MCP_JS_WORKER_BINARY` to the absolute path of the matching Rust server
before creating an engine. Build it from the same checkout with
`cargo build --release -p server --bin server` and set the variable to
`$PWD/target/release/server` from the repository root. The wheel does not
include the server.

```python
from mcp_js import Engine

with Engine(memory_mb=64, timeout_secs=2) as engine:
    result = engine.run_js("console.log(6 * 7)")
    print(result.output)  # 42
    if not result.ok:
        print(result.error)
```

The native library launches a fresh worker for each script. If you control
every script and accept that a fatal V8 error may terminate Python, you can
explicitly opt into the original in-process mode with
`MCP_JS_TRUSTED_IN_PROCESS=1` and no worker path. Never use that mode for
untrusted input.
JavaScript Promise awaiting is supported. `run_js` captures console output,
not an arbitrary final JavaScript expression's return value. JavaScript failures
and deadlines populate `result.error`; native API failures raise `EngineError`.
`result.artifacts` contains artifact metadata. One instance serializes calls;
`close()` is idempotent and context exit closes even if your application raises.

## Install locally

After preparing the package as described below:

```sh
uv pip install ./python
```

Or install a built wheel. There is no published PyPI release yet. Native wheels
are platform-specific; the currently tested target is Linux x86_64. The wheel
is tagged `linux_x86_64`, not `manylinux`: broad distribution compatibility is
not claimed. macOS native builds are supported by the tooling but unverified.

## Build-time preparation (maintainers only)

Build the shared library using the existing native build instructions, then:

```sh
python scripts/prepare-python-package.py \
  --library target/python-uniffi/release/libmcp_v8_uniffi.so
uv build --wheel python
```

Preparation needs `uniffi-bindgen` 0.32.0 and Cargo on PATH. It copies generated
bindings into the private `mcp_js._bindings` module and bundles the corresponding
shared library. No generated bindings or compiled binaries are checked into Git.
Use a host-native shared library; do not package a cross-compiled library with
this host's wheel tag. Package builds fail if preparation has not been done.

The generated package is independent of the repository, build toolchain, and
original shared-library path at runtime. Test the installed wheel from outside
the checkout with `python -m unittest discover -s /path/to/python/tests`.
