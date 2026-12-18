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
script starts with no variables from earlier runs by default.

A new run evaluates the operator's optional initialization script, then
the optional pre-run script, then the caller's code. For example, the
operator can define a formatting function in the first module and use it
to prepare a report header in the second. A value assigned to `globalThis`
is visible to the caller. Module-local variables stay private to their
module. All three stages have the caller's permissions and share the
same time, memory and output budgets. A setup script that makes a
downstream call spends part of the request's network budget.

[Setup scripts](../how-to/wasm-server.md#prepare-each-run) run again for
each submission, even in one stdio process. Restoring a snapshot replaces
the initialization step. Direct tool forwarding and lookups skip both stages.

## What a heap ID keeps

On WASIX, a [snapshot](../how-to/wasm-server.md#save-and-restore-globals)
stores a graph of data rooted in new properties of `globalThis`. For
example, two requests can start from the same saved shopping cart, add
different items and save separate versions. Each gets its own copy of
the cart. Loading a snapshot never reruns the code that built it, so
restoring the cart cannot repeat an earlier purchase.

QuickJS rebuilds this data in a fresh context before the pre-run script
executes. Functions, call stacks and downstream sessions cannot travel
with the cart. The caller can restore the saved data while the execution
record that holds it remains in history.

## What an execution ID keeps

By default the server waits for a script to finish, including its top-level
`await` and active timers. Each `console.log` appends text to a buffer
for the current call. For example, `6 * 7` alone produces no output.
`console.log(6 * 7)` puts `"42"` in the `output` field of the `run_js`
or `POST /api/exec` reply. This keeps stdout available for JSON-RPC on
stdio. If the script throws, the reply can contain both the output so
far and an error.

With history enabled, the server also returns an `execution_id`. It
identifies one run. For example, the [inventory tutorial](../tutorials/wasm-server.md)
makes two stock lookups inside one script. Reading the total again
through `get_execution_output` uses the saved console text, so neither
stock lookup runs again. `list_executions` lets a caller find a recent
ID. `get_execution` reads its current status, timing, diagnostics,
artifact metadata and any saved heap ID.

By default, a stdio client can read recent runs while the process stays
open. WCGI discards the instance after each HTTP response, so its next
request needs [a shared history volume](../how-to/wasm-server.md#keep-execution-history-across-requests)
to find a previous run. The host keeps records on `/executions`,
separate from files the script can access under `/data`. The caller's
identity and policy determine which records it can read.

## How a job outlives its request

With [background jobs](../how-to/wasm-server.md#run-background-jobs)
enabled, the WASIX gateway can return an execution ID as soon as it
queues a script. A separate worker claims that record and writes progress
to the same volume. This lets the caller read partial logs even after
the process that accepted the request has exited.

The worker checks the caller's permissions and JWT expiry before
execution. Cancelling a queued job prevents it from starting. A running
script stops cooperatively, so cancelling after a purchase has reached
the stock service cannot undo the order. The worker avoids duplicate
side effects by never replaying a dispatched job automatically.

## What an artifact key keeps

Suppose two runs write a CSV with `artifact("stock", "text/csv", csv)`.
Both return their own CSV inline. With artifact storage enabled,
`get_artifact` returns the latest value for that caller and key. The
first run's history still describes its original output. Each write
takes effect immediately, so an exception later in a script leaves
earlier writes in place. A client that needs a particular version should
save the inline bytes or use a distinct key and check the stored
`execution_id` when history is enabled.

The server keeps three kinds of data separately.

| Mount | Access | Lifetime |
|---|---|---|
| `/executions` | By caller and execution or heap ID | 64 slots shared across callers. Only finished runs can be evicted. |
| `/artifacts` | By caller and artifact key | Survives history eviction. A new write to the same key replaces its bytes. |
| `/data` | By guest filesystem path | Shared across callers with file permissions. Concurrent scripts can change the same file. |

Stdio defaults to separate in-memory stores for executions and artifacts.
HTTP requires a dedicated volume for each store you want to keep. A client
can [save artifacts](../how-to/wasm-server.md#keep-artifacts-across-requests)
without retaining console logs or granting guest filesystem access.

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

The native V8 and QuickJS implementations share an execution interface
for submitting code, listing runs and reading status and console pages. Each host
controls scheduling and storage. The [native server](async-execution.md)
and WASIX with a worker can both return an ID while a job runs.
Portable WASI runs synchronously. All three use the same line and
byte offsets for console output.

The engines also share artifact metadata and content encoding, program
preparation, TypeScript stripping and the JavaScript interface to
managed tools. The Wasm build selects a
host profile at compile time. Its tool providers own distinct names
and implement discovery and execution. Both profiles supply local
tools. The WASIX profile can also register the forwarding provider.
This keeps socket dependencies out of the portable binary.

QuickJS can interrupt script execution, but compilation and a blocking
host operation can outlast a script deadline. The host sets the outer
resource limits. For long-lived streams, interactive MCP calls, child
processes or V8 heap snapshots, use the native server.
[Issue #491](https://github.com/r33drichards/mcp-js/issues/491) tracks
the remaining differences.

See [the package and limits reference](../reference/wasm-server.md),
[configure downstream tools](../how-to/wasix-mcp.md) or
[grant HTTP and import access](../how-to/wasix-network.md).
