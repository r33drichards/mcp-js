# Run JavaScript in Python

Build a Python script that asks JavaScript to total a list of prices.
Then give it a bad input and recover on the same engine.

## 1. Install the local package

Use Python 3.10 or later on Linux x86-64. Follow the
[release kit instructions](../install/github-release-packages.md#python-and-static-uniffi-kits)
to verify and extract the kit for your libc. In the directory containing
`embedded/`, create a virtual environment and install the bundled package.

```sh
python3 -m venv .venv
. .venv/bin/activate
python -m pip install ./embedded/python
```

The kit includes the generated bindings and shared library. This installation
uses a local directory. There is no public PyPI release to install by name.

## 2. Capture a total

Save this as `total.py`. The host policy allows `console.log`, which uses
level zero. The engine captures the output so Python can read it.

```python
from mcp_js import Engine

policies = {
    "console": {
        "pre": [{"url": "inline:js:function pre(i) { return {allow:i.level===0} }"}]
    }
}

with Engine(memory_mb=64, timeout_secs=2, policies=policies) as engine:
    if not engine.v8_sandbox_enabled():
        raise RuntimeError("Sandbox unavailable")
    result = engine.run_js("console.log([12, 30].reduce((a, b) => a + b))")
    if result.ok:
        print("Total:", result.output.strip())
    else:
        print(result.error)
```

Run `python total.py`. You should see `Total: 42`. Try removing
`console.log` and leaving just the expression. The calculation still
succeeds, but `output` is empty. It holds the captured console text.

## 3. Recover from an error

Replace the contents of `total.py` with the following. The first call
rejects a negative price. The second validates the corrected calculation.
Both snippets use only computation, so this version needs no policy.

```python
from mcp_js import Engine

with Engine() as engine:
    invalid = engine.run_js("if (-3 < 0) throw Error('negative price')")
    print("Rejected:", not invalid.ok and "negative price" in invalid.error)
    corrected = engine.run_js("if (12 + 30 !== 42) throw Error('bad total')")
    print("Corrected:", corrected.ok)
```

Run `python total.py` again.

```text
Rejected: True
Corrected: True
```

The guest error was a result you could inspect. Leaving the `with` block
closed the engine. Read about [engine lifetime](../concepts/python-sdk.md),
[handling native failures](../how-to/python-sdk.md), the
[Python API](../reference/python-sdk.md) and
[limits on binary transfers](../reference/embedded-runtime.md).
