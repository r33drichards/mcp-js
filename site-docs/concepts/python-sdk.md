# Python engine lifetime and results

A Python `Engine` owns a native runtime for the lifetime of its context
manager. The [Python tutorial](../tutorials/python-sdk.md) reuses one engine
for two calls, even when the first guest program throws. The distinction
between an engine and a guest execution explains why that works.

## One engine, fresh guest state

The public wrapper loads the shared library bundled with `mcp_js`. Python
passes configuration to the generated UniFFI bindings when it creates the
engine. No listening socket or separate server is involved.

The wrapper serializes calls and shutdown on one instance. Each `run_js`
executes in a fresh stateless guest. A value assigned to `globalThis` in
one call disappears before the next. Reusing the engine retains the host's
configuration and limits. The public wrapper does not offer persistent
sessions or heap IDs.

A guest can use `await` while Python waits synchronously. A long-running
guest can therefore keep the calling Python thread busy waiting, including
the thread running an asyncio event loop.

## A result has two parts

A successful calculation can produce no text. The final expression
`12 + 30` computes a value and discards it. `console.log(12 + 30)` requests an
external operation. When the console policy allows it, Python receives
the captured text in `result.output`. With no grant the write fails and
`result.error` explains the denial.

This is why the wrapper exposes both `output` and `ok`. An empty string
does not establish whether a program succeeded. A guest exception, policy
denial or execution timeout can be reported after the native call completed
normally. A failure to load the library or use a closed engine instead raises
`EngineError` in the host.

## Memory belongs to the process

The Python object, native runtime, guest heap and buffer backing storage all
contribute to the process's resident memory. The heap setting bounds only
part of it. A native operation returning Rust-owned bytes to guest JavaScript
adds a copy inside V8. Receiving ordinary console text in Python is a
different operation. See [runtime limits and overhead](../reference/embedded-runtime.md).

[Configure the Python SDK](../how-to/python-sdk.md) ·
[Python API](../reference/python-sdk.md) ·
[Compare embedded libraries](../install/embedded-libraries.md)
