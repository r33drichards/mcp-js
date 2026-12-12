# Require explicit approval for every I/O operation

**Draft for discussion.** This plan changes no runtime behavior.

## Problem statement

A pre-hook might log a request, normalize arguments or reject invalid input.
A logger returning `true` means processing can continue. It grants no
permission to read, write or call a host service.

[Subprocess execution](https://github.com/r33drichards/mcp-js/pull/442) and
[run_js_file](https://github.com/r33drichards/mcp-js/pull/455) motivate a
shared rule across all I/O. Adding an operation should never require its
author to remember to opt into authorization.

## Goal

**No explicit approval, no I/O.** Every I/O attempt mediated by mcp-js
requires an explicit allow decision on the final request. Pure computation
can run without a policy. Apply the same rule in embedded and server modes.

Cover reads as well as writes, including filesystem access, module loading,
network traffic, process execution, standard streams, artifacts, persistent
heaps, MCP tools and host callbacks. Include I/O initiated by hooks, virtual
executors, background jobs and the runtime itself. Treat unknown operation
types as denied until classified.

The trusted host acquires configuration and hook source before starting
the runtime. That authority stays with the host. All I/O mediated by the
runtime requires approval, including I/O requested by hook code.

## I/O inventory

Use this as the functional checklist for implementation. Each row groups
operations by effect. These are proposed coverage requirements. The
[current policy reference](../../site-docs/concepts/policies.md) lists six
categories today (`fetch`, `filesystem`, `subprocess`, `modules`, `mcp_tools`
and `run_js_file`). A row here does not imply a working configuration key.

### Guest and embedded calls

**Every operation in all nine categories below must support configurable
pre-hooks and post-hooks and require explicit approval of the final request.**
A pre-hook can observe, rewrite, approve or veto. Run post-hooks after
execution and before returning the result. They cannot authorize an effect.

Apply this contract to each step, including operations on existing handles.
For example, WebSocket connect, send, receive and close each have their own
hook points and permission decision. A connect grant alone permits none of
the other three. Treat guest-requested close separately from mandatory
runtime cleanup. Use the same rules for direct calls and implicit work such
as DNS resolution during fetch. Pass credential references and redacted
metadata to hooks so observing an operation does not disclose secrets.

| Surface | Operations to cover |
| --- | --- |
| Files and directories | Read, write, append, copy, rename, remove, mkdir, list, check existence, stat, lstat, read links, create symlinks, open streamed writes, write chunks and close. Include sync and async calls, virtual files and host mounts. Check both endpoints of copies and moves. |
| Code loading | Read the entry file for `run_js_file`, resolve and load static, dynamic and transitive imports, fetch packages, read and populate caches, load configured Wasm files. |
| Fetch | Resolve DNS, connect, negotiate TLS, attach credentials, send requests, read responses, follow redirects and retry. |
| TCP and UDP | Listen, accept, connect, bind, send, receive, read, write, shut down, reset and close sockets or listeners. |
| HTTP/2 | Connect, ping, open requests, send data, receive responses, read, cancel or drop streams and close sessions. |
| WebSocket | Connect, send, receive, close and drop connections. |
| Processes | Launch commands, pass environment and working directory, supply stdin, collect stdout, stderr and exit status. Include synchronous and asynchronous APIs. |
| MCP and host calls | List servers, discover tools, call tools, exchange results and dispatch embedded host callbacks. |
| Output and artifacts | Emit console output, list artifacts, inspect metadata and read or write payloads. |

### Service and runtime I/O

| Surface | Operations to cover |
| --- | --- |
| Runtime configuration and evaluation | Authorize runtime reads of environment, secrets, keys and certificates, dynamic resource loading and remote evaluator requests. The host supplies initial and replacement hook definitions in memory. |
| Identity | Verify credentials against external services, retrieve keys, exchange or refresh OAuth tokens and access stored credentials. |
| Server transports | Bind listeners, accept requests, read and write MCP stdio, SSE and streamable HTTP, serve HTTP APIs and functions, stream results and close connections. |
| Sessions and heaps | Load and save session state, restore and persist heaps, manage tags, ownership, session logs, console payloads, retention and deletion. |
| Filesystem snapshots | Mount overlays, read and write chunks and trees, push or reset labels, access reflogs, merge snapshots and collect unused data. |
| Storage | Read, list, write and delete local files, caches and S3 blobs. Query and update sled, SQLite or DynamoDB metadata. |
| Scheduling and clustering | Enqueue and claim work, exchange worker messages, persist job status and results, communicate with peers and replicate Raft logs and snapshots. |
| Diagnostics | Write logs and audit records, export configured telemetry and serve status or metrics requests. |

Apply these rows to ordinary calls, hooks, real and virtual executors,
`next()`, retries and background jobs. For example, approving an MCP call
does not implicitly approve a token refresh or audit write. Record who
initiates each effect and which policy covers it. Keep resource cleanup
possible after a denial without granting further data access.

**Boundary cases to classify during implementation.** Review config and
executable-path queries, exit requests, clocks, timers, random bytes and
UUIDs. Distinguish cached or simulated values from actual host interaction.
Require policy for runtime-mediated host I/O, including OS entropy reads. In-memory parsing,
encoding, compression, hashing and computation on supplied bytes are pure
with respect to I/O. Track runtime-internal effects separately from guest
permissions so a guest cannot grant itself access to backing stores.

## Proposed solution

### Build the hook registry in the trusted host

The CLI is an embedding application. Use the same in-process builder for
the CLI and library callers. The host supplies the initial policy through
ordinary hooks. No separate bootstrap policy or worker process is needed.

1. **Acquire.** The CLI reads operator-selected configuration and resolves
   hook file references into source bytes. Embedders can supply JavaScript
   or Rego directly from memory, bundle it with the application, or register
   native callbacks. Only the host selects these inputs. Guest requests
   cannot choose initialization paths or trigger a trusted reload.
2. **Build.** Validate definitions, compile supplied source and freeze the
   ordered registry before accepting work. The builder never fetches missing
   source. Supply startup dependencies in memory. If initialization executes
   hook code, deny its I/O until the registry is ready. Fail startup on
   invalid definitions or missing dependencies. An empty registry still
   permits pure computation.
3. **Run.** Apply the decision rules below to every runtime I/O attempt.
   Loading a filesystem hook from disk gives the guest no permission to
   read that file. Dynamic imports, nested effects and remote evaluations
   require independent approval.
4. **Reload.** The host builds a complete replacement using the same checks.
   Publish it atomically for new attempts. Each attempt uses one registry
   throughout. Keep the previous registry if validation fails.

Illustrative Rust API for a host that embeds source and supplies a native
function named `check_file_access`. The names are provisional.

```rust
let runtime = Runtime::builder()
    .pre_hook("fetch", Hook::javascript(include_str!("fetch.js")))
    .pre_hook("filesystem", Hook::native(check_file_access))
    .pre_hook("subprocess", Hook::rego(include_str!("exec.rego")))
    .build()?;
```

Native hooks participate in the same ordered pre- and post-hook chains.
Map native pre-hook decisions to the same allow, deny, abstain and rewrite
outcomes as source hooks. A callback failure stops execution. Only the
host can register native functions. Invoking a registered decision hook is
part of policy evaluation. Guest calls to host tools remain separate I/O
operations that require approval. Direct native code runs with host
privileges, so the embedder owns any I/O it performs outside mcp-js.

### Require an explicit pre-hook decision

Enforce this in [HookChain](../../server/src/engine/hooks.rs) for every I/O
attempt. Keep existing CLI hook file references. The runtime determines
authorization from the results of the pre-hooks in declaration order.

```json
{
  "fetch": {
    "pre": [
      { "url": "file:///etc/hooks/audit.js" },
      { "url": "file:///etc/hooks/check-destination.js" }
    ]
  }
}
```

| Pre-hook result | Meaning |
| --- | --- |
| No return value or bare `true` | Abstain. Continue without granting permission. |
| `{ allow: true }` | Approve the request as seen by this hook. Continue checking later hooks. |
| `{ allow: false }` or bare `false` | Deny immediately. No other approval can override a veto. |
| Valid rewrite | Apply the rewrite and clear prior approval. Require fresh approval. |
| Malformed decision, exception or timeout | Stop and deny, even after approval. |

For example, an audit hook can return nothing. If the destination check
returns `{ allow: true }`, the request may proceed. If a later hook changes
the destination, the new request needs its own approval. Reject a result
that combines a rewrite with approval to keep the approved input unambiguous.

### Enforce the decision at execution

1. **Configure.** Leave unconfigured I/O disabled. Validate hook definitions
   at load time and retain the last valid configuration on failed reload.
   A configured hook alone cannot establish approval.
2. **Prepare.** Start each attempt without approval. Normalize the request
   before evaluation. Keep caller identity and origin under host control.
   Any later change to the effective input, including runtime injection,
   clears approval. Any nested I/O needs an independent decision.
3. **Decide.** Require at least one explicit approval of the final input
   and no veto. Otherwise report the operation and reason, for example
   `websocket.send denied because no pre-hook approved the final request`.
   Treat an existing nonempty `policies` chain as a final pre-hook. Preserve
   its configured combination mode. Its aggregate allow counts as approval.
   Its denial, missing decision or evaluation failure blocks execution.
4. **Execute.** Pass the approved input unchanged to the real or virtual
   executor. Recheck each retry, redirect and execution through `next()`.
   Post-hooks can filter a result but cannot authorize an earlier effect.

### Account for nested I/O

A hook that writes an audit record needs its own write policy, even when
the parent request has been approved. Evaluate nested effects through the
policy step without re-entering the same user hooks. Deny evaluation cycles.
For a remote evaluator, a local hook must approve the connection before
the runtime contacts the evaluator. Deny the operation if the evaluator
would have to authorize its own connection.

### Roll out the contract

Inventory I/O operations and record each operation's policy, caller context,
executor and tests. Start with subprocess and `run_js_file`, then cover the
remaining categories before declaring the requirement met. Document the
breaking change for observer-only configurations. Keep observers and transformers
in `pre` and add an explicit policy for each intended effect.

### Update documentation with the implementation

1. Revise [Hooks](../../site-docs/concepts/hooks.md) and
   [Security policies](../../site-docs/concepts/policies.md) together.
   Explain the runtime default and show the error for missing approval.
   Correct the observer-only example and flow diagram. Show an observer returning
   true, a rewrite followed by the final policy decision and a denied request
   that never reaches its executor.
2. Publish the inventory in the policy reference. Map each operation to its
   public API, effective input, policy key, caller, default outcome and test.
   Document the pre-hook input and post-hook result for every guest and
   embedded operation, including which fields can be changed or are redacted.
   Identify host-only decisions and link the relevant capability guides.
   Keep proposed behavior labeled until it ships.
3. Update the [CLI](../../site-docs/reference/cli-flags.md),
   [configuration](../../site-docs/reference/config-file.md) and
   [embedded API](../../site-docs/reference/uniffi-bindings.md) references.
   Show how the CLI resolves hook files and how embedders preload source
   and register native callbacks. Document the host trust boundary,
   callback lifetime, reload failures and denial errors.
   Update the [project](../../README.md), [Node](../../node/README.md) and
   [Python](../../python/README.md) quickstarts.
4. Add a before-and-after migration to the
   [policy guide](../../site-docs/how-to/policies.md) and
   [upgrade notes](../../site-docs/reference/release-upgrade.md).
   Show an observer-only setup, a policy-only setup and a hook with a separately
   authorized audit write. Explain which enable flags still apply and how
   to grant the minimum required access in server and embedded modes.

## Success criteria

- [ ] In both modes, empty chains, post-hooks alone and observers returning
      nothing or bare true cannot grant access. An explicit approval with
      observers before or after it succeeds. A veto wins in either order.
- [ ] Approval followed by a rewrite fails without fresh approval. A rewrite
      followed by explicit approval succeeds. Test mixed rewrite and approval
      results, runtime input changes and both legacy policy combination modes.
- [ ] For every operation in the nine guest and embedded categories, verify
      the order with recording hooks and a fake executor. An allowed call
      runs pre-hooks → approval check → executor → post-hooks. A policy-only allow
      works. Observer-only and denied calls never reach the executor.
- [ ] Test follow-up operations independently. With permission only to
      connect a WebSocket, guest send, receive and close attempts each
      require their own decision. Runtime cleanup still releases the socket.
- [ ] Without approval, pure computation succeeds and all attempted I/O is denied.
- [ ] Every registered I/O operation in both modes passes shared allow and
      deny tests. New unclassified operations fail closed.
- [ ] An ordinary pre-hook returning true, an executor or a capability alone cannot
      enable I/O. An earlier veto still stops an otherwise allowed request.
- [ ] Missing final approval, malformed results, timeouts and vetoes produce zero
      calls to the corresponding executor, verified with a recording fake.
- [ ] Each real or virtual execution uses the exact approved input. Retries,
      redirects and nested hook I/O receive independent decisions.
- [ ] Run equivalent CLI and embedded cases with preloaded source. Verify
      that runtime construction makes no file or network requests for hooks
      and guest reads of the CLI's hook files still require approval.
- [ ] Exercise native and source hooks together. Verify ordering, abstention,
      approval, veto, rewrite invalidation and callback errors.
- [ ] Reject startup I/O from hook code, missing dependencies, guest changes
      to the registry and remote evaluation cycles. Verify a locally approved
      evaluator request can proceed.
- [ ] Invalid startup definitions prevent execution. Failed reloads preserve
      the active registry. Concurrent attempts never mix registry versions.
- [ ] Migration examples cover the server and embedded APIs, including
      policy-only configurations and hooks that perform their own I/O.
- [ ] Every inventory row maps to documented decisions and tests. Reconcile
      the list against registered operations and service entry points in CI.
- [ ] Run the documented allow and deny examples for server and embedded
      callers. The docs build and link checks pass.
