# mcp-js Python library

```python
from mcp_js import Engine

with Engine(memory_mb=64, timeout_secs=2) as engine:
    result = engine.run_js("if (6 * 7 !== 42) throw Error('unexpected product')")
    print(result.ok)  # True
    if not result.ok:
        print(result.error)
```

Pure computation works with no policies. To capture guest `console.log`,
supply a host-controlled dictionary using the server's
[policy schema](https://r33drichards.github.io/mcp-js/concepts/policies/).

```python
policies = {
    "console": {
        "pre": [{"url": "inline:js:function pre(i) { return {allow:i.level===0} }"}]
    }
}
with Engine(policies=policies) as engine:
    print(engine.run_js("console.log(6 * 7)").output)  # 42
    assert not engine.run_js("console.error('blocked')").ok
```

Keep the dictionary under host control. The engine compiles the supplied
hooks on creation. A bare `true` abstains and grants no permission.

The package loads its bundled UniFFI shared library directly. Import, engine
creation, execution, and close never invoke a shell, Cargo, or a server process.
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

Pure computation works without a policy. Guest console writes, artifacts and host calls require explicit approval. See the [policy migration](https://r33drichards.github.io/mcp-js/how-to/policies/#observer-migration).
