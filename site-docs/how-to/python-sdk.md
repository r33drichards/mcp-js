# Embed the Python SDK

Use the public `mcp_js` package for synchronous, stateless JavaScript
execution. For a first run, follow the [Python tutorial](../tutorials/python-sdk.md).

## Install and check the engine

On Linux x86-64 with Python 3.10+, extract the
[kit matching your libc](../install/github-release-packages.md#python-and-static-uniffi-kits)
and run the following in your application's virtual environment.

```sh
python -m pip install ./embedded/python
python -c 'import mcp_js; print(mcp_js.__file__)'
```

Run this check from outside the source checkout to confirm that the installed
package can load its own native library.

```python
from mcp_js import Engine

with Engine() as engine:
    if not engine.v8_sandbox_enabled():
        raise RuntimeError("Expected a sandboxed build")
    result = engine.run_js("if (6 * 7 !== 42) throw Error('bad product')")
    if not result.ok:
        raise RuntimeError(result.error)
```

## Allow log output and deny other console levels

Keep the policies dictionary in the host. A hook that returns a bare `true`
abstains. Return an explicit `allow` decision to grant the operation.

```python
from mcp_js import Engine

policies = {
    "console": {
        "pre": [{"url": "inline:js:function pre(i) { return {allow:i.level===0} }"}]
    }
}

with Engine(policies=policies) as engine:
    log = engine.run_js("console.log(await Promise.resolve('ready'))")
    assert log.ok and log.output.strip() == "ready"
    denied = engine.run_js("console.error('blocked')")
    assert not denied.ok and not denied.output
```

Treat guest output as untrusted data. Validate the decoded fields before
using guest-produced JSON in a host operation.

## Handle guest errors separately from engine failures

Check `result.ok` before consuming output. A JavaScript exception or deadline
returns an unsuccessful result. An invalid native configuration or a call
after shutdown raises `EngineError`.

```python
from mcp_js import Engine, EngineError

try:
    with Engine(memory_mb=64, timeout_secs=2) as engine:
        for code in ["throw Error('bad input')", "1 + 1"]:
            result = engine.run_js(code)
            if not result.ok:
                print("Guest failed:", result.error)
                continue
            print("Guest completed")
except EngineError as exc:
    print("Engine failed:", exc)
    raise
```

One instance serializes calls. In an asyncio service, move the synchronous
call off the event loop with `await asyncio.to_thread(engine.run_js, code)`.
Set the engine timeout as well. Cancelling the Python wait cannot undo work
already running in a thread.

## Build a local package

For a glibc development host, work from the matching checkout with the
[UniFFI build tools](generate-uniffi-bindings.md#prerequisites), Python 3.11+
for the build scripts and a virtual environment. If you have a matching
extracted kit, set `MCP_JS_V8_BUNDLE` to its absolute directory to reuse V8.

```sh
scripts/build-embedded.sh
python3 scripts/prepare-python-package.py \
  --library target/embedded/release/libmcp_v8_uniffi.so
python3 -m pip install ./python
```

For the musl target the library lives under
`target/embedded/x86_64-unknown-linux-musl/release/`. Build wheels on the
target platform. A `linux_x86_64` wheel tag alone cannot distinguish glibc
and musl.

## Diagnose an import or startup failure

| Symptom | Check |
| --- | --- |
| Missing native bindings | Check the printed module path for a local checkout shadowing the installed package. Reinstall the prepared `python/` directory. |
| Loader error | Check architecture and libc in the Python process's environment. On Alpine, install `libstdc++` and use the musl kit. |
| Empty output | Check `result.error`, the console grant and whether the guest wrote any text. |
| Engine closed | Move calls inside the context manager or create a new engine. |

See [Python API](../reference/python-sdk.md),
[engine lifetime](../concepts/python-sdk.md) and
[runtime limits and overhead](../reference/embedded-runtime.md).
