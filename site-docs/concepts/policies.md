# Security policies (OPA/Rego)

mcp-v8 gates each capability exposed to guest JavaScript — network access, filesystem operations, subprocess execution, ES module imports, and upstream MCP tool calls — through an embedded policy engine. This page explains the design of that system, the trade-offs between local and remote evaluation, and the exact information each category of policy receives.

> **Direction:** policies are implemented in terms of [hooks](hooks.md) — a configured policy chain runs as the final *pre hook* of its operation. The `policies` key remains fully supported, but hooks are the primary vocabulary going forward; new gating, rewriting, and observing behavior should be written as hooks.

## The capability model

JavaScript code running inside a V8 isolate has no host access by default. Each capability is a distinct, opt-in channel:

| Capability | Enabled by | Policy category |
|---|---|---|
| `fetch()` | fetch policy present | `fetch` |
| `fs.*` | filesystem policy present | `filesystem` |
| `Deno.Command` / `child_process.exec` | subprocess policy present | `subprocess` |
| ES `import` | `--allow-external-modules` + policy | `modules` |
| `mcp.callTool()` | `--mcp-server` + MCP tools policy | `mcp_tools` |
| MCP content in JavaScript | `mcp_proxy` approval on the `js` surface | `mcp_proxy` |
| `run_js` `file` parameter | run_js_file policy | `run_js_file` |

Some APIs are omitted when unconfigured. Others remain visible and deny calls without an explicit pre-hook grant. The [operation inventory](#operation-inventory) lists the gates and their limits.

The `run_js_file` category is slightly different from the others: rather than gating a JS global inside the isolate, it gates a **host-side file read** that happens *before* execution — when a `run_js` call supplies a `file` path instead of inline `code`, the server reads that path from its own filesystem. The legacy flag alone is insufficient. A `run_js_file` policy authorizes paths individually (the path is canonicalized first, so `..` cannot escape an allowed directory).

## Startup validation

Omit a guest I/O category to leave it disabled. If you configure a category,
supply a policy, a pre-hook or a stack gate capable of approving requests.
An empty object, a post-hook alone or a stack containing only an executor
fails startup. For example, remove `"subprocess": {}` to disable subprocesses
or supply a subprocess policy. A rejected reload keeps the previous registry.

Validation checks the structure of the chain. A pre-hook can still abstain
at runtime. Each attempt requires an explicit grant, and a veto stops it.
Nested hook I/O requires its own local permissions. The standalone server
supports an optional [service policy](#service-operations).

## Default-deny within a category

When a policy chain is present, its evaluators return a boolean decision for each operation. The default rule in every well-formed Rego policy is:

```rego
default allow = false
```

Any request that does not match an explicit `allow` rule is denied. This means you only need to enumerate what is permitted, not what is forbidden.

## Policy chains and evaluation

A category's configuration holds an ordered list of **policy evaluators** (a policy chain) and an **evaluation mode**. Each evaluator is either a call to a remote OPA server or an evaluation of a local Rego engine (regorus). The chain is built once at startup from the `--policies-json` configuration.

### Evaluation modes

Two modes control how the chain's results are combined:

| Mode | Description |
|---|---|
| `"all"` (default) | Every evaluator in the chain must return `allow = true`. The first denial short-circuits the check. |
| `"any"` | The call is allowed if at least one evaluator returns `allow = true`. The first approval short-circuits. |

An empty chain grants nothing. A nonempty policy chain must allow the request even when an earlier hook explicitly approved it.

### Decision flow

```mermaid
flowchart TD
    A[JS capability call] --> B{Policy chain present?}
    B -- No --> C[Capability unavailable / JS error]
    B -- Yes --> D[Build input document]
    D --> E{Evaluate chain<br/>mode = all?}
    E -- all --> F{Next evaluator}
    F --> G{allow = true?}
    G -- Yes, more remain --> F
    G -- Yes, last --> H[Call proceeds]
    G -- No --> I[Denied — JS error thrown]
    E -- any --> J{Next evaluator}
    J --> K{allow = true?}
    K -- Yes --> H
    K -- No, more remain --> J
    K -- No, last --> I
```

## Pre/post hooks

Hooks generalize the policy gate: ordered `pre` hooks can deny **or rewrite** an operation's input, and `post` hooks can deny or rewrite its output, with policies running as the final pre hook over the effective input. Hooks have their own page — see [Hooks: the programmable effect boundary](hooks.md) for the model, the result contract, JavaScript hooks and capabilities, per-operation mutation support, and worked examples.

## OPA vs embedded regorus

mcp-v8 supports two evaluation backends, selected by the `url` scheme in each policy source entry:

### Remote OPA (`http://` or `https://`)

The server makes an HTTP POST to `{url}/v1/data/{policy_path}` with a JSON body `{"input": <input_document>}` and reads `result.allow`. This is the standard OPA REST API. A timeout of 5 seconds is enforced per request.

**Trade-offs:**
- Policies can be updated without restarting mcp-v8.
- Adds a network round-trip to every capability call.
- Requires an OPA server to be running and reachable.
- Suitable for centralized, shared policy management.

### Embedded regorus (`file://`)

The policy (one `.rego` file or a directory of `.rego` files) is loaded into a [regorus](https://github.com/microsoft/regorus) engine at startup and evaluated in-process. The rule named by `rule` (default: `data.mcp.<category>.allow`) is evaluated against the input document.

**Trade-offs:**
- Zero network overhead; evaluation is synchronous and in-process.
- Policy changes require a server restart.
- Suitable for static policies baked into a deployment.

Both backends can be mixed in a single chain. For example: a fast local allowlist as the first evaluator, and a remote OPA as the authoritative decision-maker using `mode: "any"`.

## Per-category input documents

Each capability passes a different structured input document to the policy evaluators. Below is a summary of the key fields.

### `fetch`

```json
{
  "operation": "fetch",
  "url": "https://api.example.com/v1/data",
  "method": "GET",
  "headers": {"Authorization": "Bearer <token>"},
  "url_parsed": {
    "scheme": "https",
    "host": "api.example.com",
    "port": null,
    "path": "/v1/data",
    "query": ""
  }
}
```

The `headers` map reflects all headers sent to the upstream server, including those injected by `--fetch-header` rules. Policies can inspect the full request context.

### `filesystem`

```json
{
  "operation": "readFile",
  "path": "/data/workspace/file.txt",
  "encoding": "utf8",
  "mcp_headers": {"session-id": "abc-123"}
}
```

`destination` is present only for `rename` and `copyFile`; it is omitted entirely for all other operations (not serialized as `null`). `encoding` is present for text reads (`"utf8"`) and buffer reads (`"buffer"`); it is omitted for write and directory operations. `mcp_headers` contains any `X-MCP-*` headers (with the `x-mcp-` prefix stripped) sent during session initialization — useful for per-user path restrictions.

### `subprocess`

```json
{
  "operation": "command_output",
  "command": "echo",
  "args": ["hello"],
  "cwd": "/tmp",
  "env": {"PATH": "/usr/bin"}
}
```

`operation` is `"command_output"` for `Deno.Command.output()` and `"exec"` for `child_process.exec`. For `exec`, `args[1]` is the shell command string.

### `modules`

```json
{
  "specifier": "https://esm.sh/lodash-es",
  "specifier_type": "npm",
  "resolved_url": "https://esm.sh/lodash-es",
  "url_parsed": {
    "scheme": "https",
    "host": "esm.sh",
    "path": "/lodash-es"
  }
}
```

`specifier_type` is `"npm"` for esm.sh-hosted npm packages, `"jsr"` for esm.sh-hosted JSR packages, and `"url"` for all other URL imports.

### `mcp_tools`

```json
{
  "operation": "mcp_call_tool",
  "server": "math",
  "tool": "add",
  "arguments": {"a": 1, "b": 2}
}
```

`arguments` is `null` when no arguments are provided.

### `mcp_proxy`

Configure `policies.mcp_proxy` to negotiate modern capabilities with all
sources. Use [pre hooks](../how-to/mcp-client.md#control-proxy-access-with-hooks),
a policy chain or an authorizing stack to decide each request. This
operation accepts allow and deny decisions only. A pre hook must
return `{allow: true}` to approve. Returning bare `true` or nothing
abstains. A veto blocks the request even if another hook approves.

The hook receives the original name or URI on the selected source.
For example, when a local stdio client reads `east+docs://readme`,
the server supplies the following fixed input.

```json
{
  "caller": {"transport": "stdio"},
  "surface": "mcp",
  "server": "east",
  "method": "resources/read",
  "operation": "resources/read",
  "uri": "docs://readme"
}
```

A client request uses `surface` set to `mcp`, `js`, `app` or `bridge`.
The `operation` and `method` both carry the MCP method name. A trusted
[aggregate Apps host](mcp-client.md#apps-on-the-aggregate-endpoint)
requires both `mcp` and `bridge` approval. The isolated
[Apps endpoint](mcp-client.md#isolated-apps-endpoints) supplies a verified
HTTP identity and a server-selected `caller.app_source`. Use separate
grants for each surface. The server supplies `caller.transport` (`http` or
`stdio`), verified `issuer` and `subject` when available, and `execution_id`
for a JavaScript run. Anonymous HTTP has no verified subject. A prompt or tool
uses `name` in place of `uri`. Operations with arguments can also supply
`arguments`. Catalog pages receive a method-level check before dispatch,
then each returned item receives checks with its identifier. Apply the same
restrictions to direct reads and lookups even when a list omits a resource.

The autonomous tool catalog watch has `surface == "background"` and
**no `caller` field**. It needs approval for both `subscriptions/listen`
with `arguments.toolsListChanged == true` and `tools/list`. For example,
this pre hook approves just those background checks for `east`. It
abstains on client requests, which need their own grants.

```js
function pre(i) {
  if (i.surface !== "background") return
  const watch = i.method === "subscriptions/listen" &&
                i.arguments?.toolsListChanged === true
  return {allow: i.server === "east" && (watch || i.method === "tools/list")}
}
```

Check the surface before accessing `caller` or use optional chaining.
A client requesting its own catalog watch still needs separate
`subscriptions/listen` and catalog permissions.

For [webhooks](../how-to/mcp-client.md#deliver-events-by-webhook),
`events/subscribe` checks the original event name during discovery.
Registration also checks `arguments` and the exact `destination` URL.
Unsubscribe and `notifications/events/webhook` decisions carry both fields.
The caller policy never receives webhook secrets or event payloads.

The default local rule is `data.mcp.proxy.allow`. The example in
`policies/mcp_proxy.rego` allows a local MCP client to open the README and
the review skill on `east`. It grants no access to JavaScript or HTTP.
A configured host policy must separately approve [service operations](mcp-client.md#service-operations)
for the source, including `mcp.proxy` for each attempt.

## Security implications

- Policies run on every capability call, not just at startup. A policy that accidentally returns `true` for all inputs (e.g., missing a `default allow = false`) is an allow-all policy.
- For remote OPA, a network failure or a 5-second timeout is treated as a policy error, not a permit. The call is denied.
- The `file://` path must be an absolute path. Relative paths are not resolved.
- Directory loading picks up all `.rego` files in sorted order. Non-`.rego` files are silently ignored.

## See also

- [How-to: Security policies](../how-to/policies.md)
- [Concepts: Network access with fetch](../concepts/fetch.md)
- [Concepts: Filesystem access](../concepts/filesystem.md)
- [Concepts: Subprocess execution](../concepts/subprocess.md)
- [Concepts: ES module imports](../concepts/module-imports.md)
- [Concepts: Calling upstream MCP servers](../concepts/mcp-client.md)

## Operation inventory

Guest and embedded calls through these gates default to denial. Every row
needs explicit approval on each invocation. The [hook contract](hooks.md)
describes effective inputs and output filtering. A fixed input rejects edits.
For fixed operations the post document contains `result`, the native return
value (including JSON strings, byte arrays or null for void calls).

| Policy key | Caller and input | Result and test area |
|---|---|---|
| `filesystem` | Guest fs and embedded FsService operations carry operation, path and optional destination. Stream open uses openWriteStream, writeChunk takes id and length, closeWriteStream takes id. | Result, fs tests |
| `run_js_file` | Server resolve on the supplied path, then read on its canonical path | UTF-8 code, run_js_file tests |
| `modules` | External resolve, load, dns, connect, tls, send and read_response with specifier and resolved_url. Local resolveFile and readFile | HTTP status per hop or builtin name, module_loader tests |
| `fetch` | Guest request with URL, method, headers and parsed URL | HTTP response, fetch tests |
| `websocket` | connect with URL and protocols, send, receive, close and drop with rid | Protocol then operation results, registry tests |
| `http2` | connect and request with origin or headers, ping and close_session with session_rid, send_data, response, read, cancel_stream and drop_stream with stream_rid | Connection or request status then operation results |
| `tcp`, `udp` | Embedded loopback harness only. Listen, connect and bind use host and port. Accept, read, write, shutdown, reset, close_stream, close_listener, send, receive and close use rid where applicable. | Fixed operations, net_tcp |
| `subprocess` | Guest command_output or exec with command and args. Separate cwd, env, stdin, stdout, stderr and status checks identify parent_operation | Exit and captured streams, subprocess tests |
| `mcp_tools` | Guest list_servers, list_tools or mcp_call_tool on upstream or host provider | Lists or tool result, mcp_client tests |
| `mcp_proxy` | Surface, server, method, optional original identifier and arguments, plus caller except for background watches | Gate only, mcp_proxy_e2e |
| `console`, `artifacts` | Console write level and message length, artifact write, list, meta or read with key where applicable | Fixed operations, console and artifacts |
| `runtime` | Engine and embedded session and heap operations loadHeap, saveHeap, readSession, appendSession, listSessions, getTags, setTags, deleteTags, queryTags and pushMount | Completion metadata, embedded engine tests |
| `wasm` | Host-selected module load with name and path | Module bytes, bootstrap and embedded tests |
| `timers` | Guest sleep with delay_ms | Completion, cancellation tests |
| `entropy` | Guest get_random_values with byte length or random_uuid | Buffer fill or UUID, crypto |
| `skills` | [Discovery, reads, registration and edits](../reference/skills.md#policy-inputs) by source, URI and caller | Gate only |
| `fs_snapshot` | Engine checks with op, label and content address | Gate only |
| `oauth` | Fetch header rules acquiring or refreshing tokens with operation client_credentials or refresh_token, issuer origin and header name | HTTP status only, fetch_auth and fetch_header_injection tests |
| `evaluator` | Host local Rego source deciding each remote POST with operation evaluate and url | Boolean, opa tests |

Native callbacks run with host privileges. Hook source acquisition is a host
action. Credentials injected into HTTP/2 and WebSocket headers are redacted
in hook inputs. The guest process executable path is simulated.

### Adding a fixed-input I/O operation

Register the handler in the `fixed` section of
`server/src/engine/hooks/inventory.rs`. For example, the timer entry is

```rust
timers {
    TimerSleep: op_timer_sleep => "sleep",
}
```

This associates the Rust marker `TimerSleep` and the Deno handler
`op_timer_sleep` with the `timers` policy key and the `sleep` action.
Adding a category here creates its configuration field and hook storage,
uses the shared startup and reload validator, and includes it in the
operation tests. The default policy paths are `mcp/timers` and
`data.mcp.timers.allow` for this example.

List the handler in its extension through the registry macro.

```rust
crate::engine::hooks::inventory::registered_extension!(
    timers_ext, ops = [op_timer_sleep],
);
```

The macro checks both the Rust identifier and Deno's exported name at
compile time. A missing entry, duplicate registry name or mismatched
alias fails the build. Use the same macro for specialized handlers and
for operations that have no external effects. Each needs a classification.

Pass the metadata and the
registered operation to `Request::new`. The runtime selects the chain,
supplies the action name and issues an `Authorized<Op>` grant only after
the policy approves the operation. The backend consumes that grant.

```rust
use super::hooks::{inventory as ops, io::{Authorized, Request}};

// Inside op_timer_sleep
let input = serde_json::json!({"delay_ms": delay_ms});
let request = Request::new(&state.borrow(), ops::TimerSleep, input);
request.run(sleep).await
```

```rust
async fn sleep(grant: Authorized<ops::TimerSleep>) -> Result<(), JsErrorBox> {
    #[derive(serde::Deserialize)]
    struct Delay { delay_ms: u64 }

    let delay: Delay = grant.into_input()?;
    tokio::time::sleep(std::time::Duration::from_millis(delay.delay_ms)).await;
    Ok(())
}
```

Only the authorization module can construct a grant. Rust rejects reuse
and passing a grant to a backend for a different operation. Read targets
from the approved metadata. When payloads stay outside the policy
document, check their lengths against that metadata before doing I/O.
For sockets, ports must fit in a `u16`. Values above 65535 are rejected.

Use `run_sync` for synchronous work. Both paths run post-hooks on success.
For live handles, `begin()` returns the grant and a pending attempt.
Call `attempt.finish()` before publishing the result and release any
pending handle on failure. Embedded artifact reads, writes and listings
use the same grant types as JavaScript and retain the host origin field.

Run `python3 scripts/check-io-capabilities.py` from the repository root to
compile the real backend with valid and invalid calls in a temporary copy.

Update the table above and test the real handler. The inventory test checks
extension names in both directions for registered handlers. The shared
tests exercise missing approval, valid registration and unknown actions.
Run `python3 scripts/io-boundary/check.py` in the development shell
before opening the PR. CI checks the server library for new direct calls
to listed I/O APIs, raw Deno extension registrations and new runtime
dependencies. See `scripts/io-boundary/README.md` for the review process.
This check covers the configured APIs on the active target. Rust cannot
prove that every native library or third-party dependency uses the registry.

The `specialized` entries retain their own execution paths for features
such as request rewriting, virtual executors and protocol-specific checks.
Filesystem, Wasm, nested hook permissions and service startup retain their
dedicated validation. Service operations use the separate service inventory.

### Coverage limits

The fetch chain evaluates the request and separately checks dns for domain
names, connect, tls for HTTPS, send, attach_credentials when applicable
and read_response. Transport inputs are fixed. Their post hooks see status,
attachment confirmation or byte length. Scope request transformers to
`input.operation === "fetch"`. The HTTP client handles connection pooling
and negotiation internally, so transport checks cover requested steps
before dispatch and cannot count individual packets or pooled connections.

The unit of authorization is the effect requested by mcp-js. A database
transaction covers the database engine’s internal bookkeeping. Libraries can
pool connections and perform internal protocol work. The checks cannot
enumerate system calls made inside V8, an SDK credential provider or a remote
service. Use OS sandboxing and deployment-level egress controls as well.

## Service operations

The standalone server trusts its own infrastructure by default. It can
accept HTTP and MCP requests, start disposable workers, read execution
status, persist metadata and replicate Raft state without running a policy
evaluator. For example, polling `GET /api/executions/{id}` requires no
`execution.read` grant. Configured authentication, Host and Origin checks,
storage ownership and cluster tokens still apply.

JavaScript in V8 needs explicit permission for each I/O attempt, including
work the host performs on its behalf. For example, `fetch` needs a guest
grant even though the server can accept HTTP requests. Console output
requires `console` even when the server can read its execution records.

To restrict infrastructure too, supply a local `service` entry. This enables
the checks below in the server and its disposable workers. Each status poll
then needs transport and `execution.read` approval. Removing the entry removes
these extra restrictions. An empty, null or invalid entry fails startup.
Embedded hosts retain the [explicit service grant requirement](../reference/uniffi-bindings.md)
for host I/O.

Service inputs have a fixed shape. For example, a local HTTP listener checks

```json
{"caller":"service","operation":"transport.bind","metadata":{"protocol":"http","address":"127.0.0.1:8080"}}
```

Use local `pre` hooks or `policies` with default rule `data.mcp.service.allow`.
A missing grant, an observer alone, a veto, a rewrite or an unknown operation
denies the attempt. Service checks run at the call site, including background
tasks. The evaluator accepts local, capability-free definitions to avoid
dependency cycles. It rejects remote evaluators, middleware stacks and post
hooks for this category. Guest hooks can independently filter returned data.
An optional diagnostic denied by policy is discarded. Dropping a resource
after denial remains possible.

The table lists the host-side checks by caller and executor. The
`service_inventory_requires_independent_grants` test exercises denial,
abstention and approval for every listed operation. Additional tests in the
last column exercise each subsystem.

| Caller and executor | Operations under `service` | Metadata and tests |
|---|---|---|
| MCP stdio, HTTP and SSE | `transport.resolve`, `transport.bind`, `transport.accept`, `transport.read`, `transport.write`, `transport.flush`, `transport.close`, `transport.request`, `transport.respond` | Protocol, address, byte count, route template and method. transport, stdio_e2e |
| Diagnostics | `diagnostics.log`, `diagnostics.status` | Byte count or route. transport, cli_endpoints_e2e |
| Runtime | `runtime.environment`, `runtime.executable`, `runtime.signal`, `runtime.entropy` | Variable name, purpose or signal. bootstrap, http_functions |
| HTTP function registry | `functions.open`, `functions.read`, `functions.write`, `functions.flush` | Registry operations. http_functions |
| Identity and OAuth | `identity.jwks`, `identity.discover`, `identity.register`, `identity.exchange`, `identity.refresh`, `identity.readCredential`, `identity.writeCredential`, `identity.clearCredential`, `identity.cachePath`, `identity.listen`, `identity.accept`, `identity.readCallback`, `identity.writeCallback`, `identity.launch`, `identity.prompt`, `identity.nonce` | Origin, grant purpose or credential store reference. session, mcp_oauth |
| Upstream MCP | `mcp.connect`, `mcp.attachCredential`, `mcp.discover`, `mcp.proxy`, `mcp.call`, `mcp.webhookResolve`, `mcp.webhookDeliver`, `mcp.webhookReceive`, `mcp.receive`, `mcp.listStubs`, `mcp.stub`, `mcp.send` | Server, transport, method, continuation flag or tool name. mcp_client, mcp_stub_e2e, mcp_proxy_e2e |
| Cluster and Raft | `cluster_open`, `cluster_read`, `cluster_scan`, `cluster_write`, `cluster_flush`, `cluster_bind`, `cluster_accept`, `cluster_receive`, `cluster_respond`, `cluster_rpc`, `cluster_entropy` | Peer, node or tree. cluster_regressions |
| Scheduling | `scheduler_reserve`, `scheduler_submit`, `scheduler_admit`, `scheduler_cancel`, `scheduler_status`, `scheduler_read`, `scheduler_write`, `scheduler_flush`, `scheduler_open`, `scheduler_secret`, `scheduler_entropy` | Worker, job or store. scheduled_worker |
| Execution workers | `worker_prepare`, `worker_launch`, `worker_request`, `worker_response`, `worker_read`, `worker_write` | Operation, endpoint or purpose. execution_worker |
| Blob stores and caches | `blobRead`, `blobWrite`, `blobDelete`, `blobList`, `blobScope`, `blobCollect`, `blobLease` | Backend, domain and key hash. heap_storage |
| Metadata and SDKs | `metadataGet`, `metadataPut`, `metadataDelete`, `metadataScan`, `metadataCompareAndSwap`, `metadataGenerateId`, `metadataTreeNames`, `metadataFlush`, `storageOpen`, `storageCredentials`, `storageRequest` | Backend, domain, key and tree hashes or method and origin. heap_storage::guard |
| Execution registry | `execution.register`, `execution.read`, `execution.persist`, `execution.list`, `execution.retention`, `execution.evict`, `execution.collect` | Execution ID or retention scope. execution::service_tests |
| Console and artifacts | `console.persist`, `console.read`, `artifact.open`, `artifact.grants` | Execution ID and page length or store scope. artifacts_e2e |
| Session log | `session.append`, `session.list`, `session.read`, `session.fork`, `session.retention`, `session.flush` | Session or retention scope. session_log |
| Heap tags | `tags.read`, `tags.write`, `tags.merge`, `tags.delete`, `tags.query` | Heap or query scope. heap_tags |
| Host skill catalog | `skills.readdir`, `skills.read` | Absolute directory or file path. skills_e2e |
| Filesystem snapshots | `snapshot.create`, `snapshot.resolve`, `snapshot.push`, `snapshot.reset`, `snapshot.log`, `snapshot.list`, `snapshot.pull`, `snapshot.warm`, `snapshot.commit`, `snapshot.merge`, `snapshot.collect` | Label or snapshot ID. fs_labels, fs_snapshot_e2e |
| Owner binding | `ownerRead`, `ownerClaim`, `ownerFlush` | Backend. owner_binding |
