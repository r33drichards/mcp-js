# Node.js host and guest execution

In the [wiki search tutorial](../tutorials/node-package.md), `pages` lives
in the Node.js process. The guest can search it through `mcp.callTool`,
but evaluating `pages` in the guest cannot read the Node.js variable.
The two JavaScript environments have separate globals and lifetimes.

## Two JavaScript environments

Node.js loads a Node-API wrapper and the native engine. The engine creates
a guest V8 isolate to execute `run_js`. The host's imports, credentials and
JavaScript objects stay on the Node.js side unless host code exposes them.
The guest sees the capabilities provided by the engine and permitted by
[policy](policies.md).

A synchronous `callTool` holds the Node.js thread while the engine works.
`callToolAsync` lets the host event loop serve other work during the wait.
A guest `await` controls the guest's execution. It does not turn a synchronous
host invocation into an asynchronous one.

## What happens during a host call

`ToolRuntimeBuilder` binds a set of host functions to an engine. Each
`runJs` call opens its own request channel. The wiki example uses three steps.

1. The guest asks for `noisy/wiki_search`. The engine checks the MCP tools
   policy before dispatch.
2. The wrapper decodes the arguments and passes them to the Node.js handler
   with a cancellation signal. The handler validates the query and searches
   its own in-memory list.
3. The handler's JSON reply returns as MCP text content. Guest code chooses
   what to print. The separate console policy controls that write.

A schema describes the function to callers. The handler still has to
validate arguments and enforce application permissions. Independent calls
can be outstanding at the same time. Aborting a run closes its channel
and signals the handlers. An effect already committed by a handler can
survive cancellation.

## Which data gets copied?

The wiki example exchanges JSON text. A native operation that hands
Rust-owned binary bytes to the guest as a typed array takes a different
path. The sandboxed engine copies those bytes into V8-owned storage.
The [1 MiB timings](../reference/embedded-runtime.md#measured-latency) measure
that path. They do not measure the time to dispatch a Node.js callback.

Both environments share the same process. Use a separate server when
the application must survive a fatal V8 failure.

[Configure host tools](../how-to/native-javascript-sdk.md) ·
[Node.js API](../reference/node-sdk.md) ·
[Compare embedded libraries](../install/embedded-libraries.md)
