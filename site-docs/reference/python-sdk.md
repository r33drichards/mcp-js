# Python SDK reference

The `mcp-js` distribution exports `Engine`, `ExecutionResult` and `EngineError`
from `mcp_js`. It requires Python 3.10+ and a compatible Linux x86-64 shared
library. The [release kit](../install/github-release-packages.md#python-and-static-uniffi-kits)
bundles the generated bindings privately.

## Engine

```text
Engine(memory_mb=64, timeout_secs=2, *, policies=None)
```

| Parameter | Accepted values | Effect |
| --- | --- | --- |
| `memory_mb` | Integer, 16–4096 | Guest heap limit in MiB |
| `timeout_secs` | Integer, 1–300 | Execution deadline in seconds |
| `policies` | Keyword-only dictionary or `None` | Host-supplied [policy map](../concepts/policies.md), compiled at creation. Pure computation needs no policy. |

The numeric parameters reject booleans. This wrapper is stateless. It
exposes no saved-heap selector or host-tool registration method.

| Operation | Return | Behavior |
| --- | --- | --- |
| `engine.run_js(code)` | `ExecutionResult` | Accepts a string, waits synchronously for execution including guest promises, and captures permitted console output. |
| `engine.v8_sandbox_enabled()` | `bool` | Reports the initialized native V8 sandbox reservation. |
| `engine.close()` | `None` | Shuts down the engine. Repeated calls are safe. |
| `with Engine() as engine` | `Engine` on entry | Closes the engine on exit, including when the body raises. |

## ExecutionResult

| Attribute | Type | Meaning |
| --- | --- | --- |
| `ok` | `bool` | True when `error is None`. |
| `output` | `str` | Captured console text, possibly empty. The final expression value is discarded. |
| `error` | `str` or `None` | Guest exception, denial or timeout message when execution failed. |
| `artifacts` | Tuple of dictionaries | Artifact metadata. Defaults to an empty tuple. |

## Exceptions

| Exception | Cause |
| --- | --- |
| `TypeError` | Wrong argument type, including non-string code. |
| `ValueError` | A numeric limit is out of range. |
| `EngineError` | Native library loading, configuration, invocation or shutdown failed, or the engine was already closed when queried or run. |

[Python tutorial](../tutorials/python-sdk.md) ·
[Handle errors and configure logging](../how-to/python-sdk.md) ·
[Runtime limits and overhead](embedded-runtime.md)
