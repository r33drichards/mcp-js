# How the WebAssembly server runs code and calls tools

There are two places WebAssembly can sit in mcp-js. With the native
server, V8 runs a script that can use [WebAssembly modules](wasm-modules.md)
supplied by the host. In the Wasmer packages, **the server itself is
the WebAssembly module**. It includes QuickJS, so an MCP client can
send JavaScript or TypeScript to a host that only runs Wasm commands.

## What belongs to a request

An MCP client can keep a stdio process open for many messages. On a WCGI
host such as Wasmer Edge, the host starts an instance for each HTTP
request. In both cases, `run_js` starts a fresh QuickJS context. A
variable created by one script is gone when the next script starts.

That choice lets two requests run on different instances without moving
a JavaScript heap between them. It also means the caller has to decide
what to keep. A script can return a file as an inline artifact, and the
client can save the returned bytes. Scratch files live for one call.
A mounted volume lives outside the instance, so writes can be visible to
other callers and two requests can update the same file concurrently.

The same lifetime applies to synchronous REST. A response from
`/api/exec` contains the result. There is no job to poll or resume.

## Where networking comes from

The portable package imports WASI Preview 1 functions and has no socket
implementation. It can still answer HTTP requests. The WCGI runner
accepts the connection, passes the request to the command and writes
the response back to the client.

The WASIX package adds a host implementation that can open outbound
connections. The host environment must allow the destination. Within
that boundary the operator can grant three independent capabilities.

| Capability | Who chooses the destination? | What does the script receive? |
|---|---|---|
| `fetch` | The script chooses a URL on an allowed origin. | A response it can read as data. |
| Remote import | The module graph chooses URLs within the import grants. | Code that executes with the script's permissions. |
| Managed MCP | The operator binds a server alias to an endpoint. | A tool result for a permitted operation. |

This separation matters when a service needs credentials. A script
can query the stock service through `mcp.callTool` without access to
arbitrary paths on that service. The host supplies the configured
downstream credential. It keeps incoming bearer tokens and downstream
session IDs out of the script. A permitted tool can still return
sensitive data, so its behavior and the trustworthiness of its server
matter as much as its name.

## How a call reaches the stock service

In the [stock tutorial](../tutorials/wasm-server.md), the MCP client
sees `east__search` and `run_js`. Both can reach the same stock service.

- **Direct forwarding.** The client supplies `east__search` and a
  product name. The forwarding provider splits the name into the
  alias `east` and tool `search`. The `mcp_proxy` policy decides whether
  this client can call the tool directly. This path starts no script.
- **Inside a program.** The client calls `run_js`. Once the execution
  policy grants the script, QuickJS can run
  `await mcp.callTool("east", "search", {q: "tea"})`. The script
  can combine several results before returning one answer.

The two paths meet at the `mcp_tools` decision for `mcp_call_tool`.
The policy sees the original server, tool, arguments and verified claims.
A restriction here applies to both paths. A listing rule controls what
a caller can discover. The call decision still applies to a client that
already knows the tool's name.

Both paths use the managed client to discover schemas, check arguments
and validate declared structured output. A tool can report an application
error even when the HTTP request succeeded. Direct callers see the MCP
error result. In JavaScript that result becomes a `McpToolError` that
the program can catch.

## Why two calls can cost fewer exchanges in one script

A downstream session begins on first use and belongs to a single
invocation. With a server that issues a session ID and has a one-page
catalog, the tutorial's two lookups in one script use six exchanges.

| Exchange | Purpose |
|---|---|
| 1–2 | Negotiate the protocol with `initialize` and send `notifications/initialized`. |
| 3 | Discover the tool and its schema with `tools/list`. |
| 4–5 | Call `search` for tea and coffee, reusing the catalog and session. |
| 6 | Attempt to close the session with HTTP DELETE. |

Two independent direct calls to the same server each start fresh and
can take ten exchanges in total. A client's own `tools/list` request
has its own budget and session too. A script shares its 16 exchanges
across servers, catalog pages, imports, fetches and cleanup. This makes
targeted discovery useful when a deployment has many servers.

A timeout after the host sends a call may mean the downstream service
completed the work and the reply was lost. Retrying a write could perform
it twice. The host leaves the decision to the caller.

## What the builds share

The native V8 and QuickJS implementations share program preparation,
TypeScript stripping, stateless results and the JavaScript interface
to managed tools. The Wasm build selects a host profile at compile
time. Its tool providers own distinct names and implement discovery
and execution. The portable profile registers only the local provider.
The WASIX profile can also register the forwarding provider. This
keeps socket dependencies out of the portable binary.

QuickJS can interrupt script execution, but compilation and a blocking
host operation can outlast a script deadline. The host sets the outer
resource limits. For long-lived streams, interactive MCP calls, child
processes, heap snapshots or background jobs, use the native server.
[Issue #491](https://github.com/r33drichards/mcp-js/issues/491) tracks
the remaining differences.

See [the package and limits reference](../reference/wasm-server.md),
[configure downstream tools](../how-to/wasix-mcp.md) or
[grant HTTP and import access](../how-to/wasix-network.md).
