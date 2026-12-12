# Require an explicit policy for every I/O operation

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

**No applicable policy, no I/O.** Every I/O attempt mediated by mcp-js
requires an explicit allow decision on the final request. Pure computation
can run without a policy. Apply the same rule in embedded and server modes.

Cover reads as well as writes, including filesystem access, module loading,
network traffic, process execution, standard streams, artifacts, persistent
heaps, MCP tools and host callbacks. Include I/O initiated by hooks, virtual
executors, background jobs and the runtime itself. Treat unknown operation
types as denied until classified.

## I/O inventory

Use this as the functional checklist for implementation. Each row groups
operations by effect. These are proposed coverage requirements. The
[current policy reference](../../site-docs/concepts/policies.md) lists six
categories today (`fetch`, `filesystem`, `subprocess`, `modules`, `mcp_tools`
and `run_js_file`). A row here does not imply a working configuration key.

### Guest and embedded calls

**Every operation in all nine categories below must support configurable
pre-hooks and post-hooks and require an explicit permission policy.**
Installing custom hooks is optional. The runtime must expose both hook
points even when the caller configures only a policy.

For each operation, run ordinary pre-hooks, evaluate the permission policy
on the final request, execute only on allow, then run configured post-hooks
on the result before returning it. An ordinary pre-hook can veto. Returning `true`
only continues the chain. A post-hook cannot undo an effect.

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
| Bootstrap and reload | Read configuration, environment, secrets, keys, certificates, hooks and policy files. Contact remote policy evaluators. |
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
Require policy for host I/O, including OS entropy reads. In-memory parsing,
encoding, compression, hashing and computation on supplied bytes are pure
with respect to I/O. Track runtime-internal effects separately from guest
permissions so a guest cannot grant itself access to backing stores.

## Proposed solution

### Require the permission label at runtime

The runtime requires at least one applicable pre-hook labeled `permission`
for every I/O operation, including newly registered operations. Enforce
this centrally in [HookChain](../../server/src/engine/hooks.rs). The host
assigns generic string labels to hooks. There is no `role` field or
configurable `require_labels` list. Labels such as `audit` are optional
metadata. Guest input cannot supply labels or change the requirement.

```json
{
  "fetch": {
    "pre": [
      { "url": "file:///etc/hooks/audit.js", "labels": ["audit"] },
      { "url": "file:///etc/policies/fetch.rego", "labels": ["permission", "network"] }
    ]
  }
}
```

Match the exact label on the current operation's pre-hooks. A post-hook
or a permission hook for another operation cannot satisfy the check.
One hook may cover several operations, but it must decide each attempt.
For example, a fetch policy grants no implicit permission for a DNS lookup.

Run ordinary pre-hooks first. Then evaluate applicable permission hooks
as decision-only checks on the final request, regardless of declaration
order. Require an explicit allow from each. For compatibility, treat an
existing `policies` chain as one permission-labeled check that preserves
its configured combination mode. An empty chain never counts.

### Enforce the decision at execution

1. **Configure.** Leave unconfigured I/O disabled. Reject attempts to enable
   I/O with an empty, invalid or missing policy. Name the operation and
   missing requirement, for example `websocket.send requires a pre-hook
   labeled permission`. Retain the last valid configuration on a failed reload.
2. **Prepare.** Apply supported rewrites, normalization and injection. Keep
   the caller identity and origin under host control. Any I/O needed during
   preparation requires its own decision before it occurs.
3. **Decide.** Evaluate the policy chain on the effective request. Proceed
   only on an explicit allow. Denial, no matching rule, an absent or malformed
   result, evaluation errors and timeouts all stop the operation.
4. **Execute.** Pass the approved input unchanged to the real or virtual
   executor. Recheck each retry, redirect and execution through `next()`.
   Post-hooks can filter a result but cannot authorize an earlier effect.

### Account for nested I/O and startup

A hook that writes an audit record needs its own write policy, even when
the parent request has been approved. Evaluate nested effects through the
policy step without re-entering the same user hooks. Deny evaluation cycles.
A host callback requires approval at dispatch. The host remains responsible
for effects it performs outside the runtime's control.

Start from an explicit policy supplied in memory by the host or launcher.
Use it to authorize bootstrap I/O such as loading a policy file or contacting
a remote evaluator. A remote evaluator cannot authorize its own initial
connection. If the required decision cannot be made locally, deny the I/O.

### Roll out the contract

Inventory I/O operations and record each operation's policy, caller context,
executor and tests. Start with subprocess and `run_js_file`, then cover the
remaining categories before declaring the requirement met. Document the
breaking change for observer-only configurations. Keep observers and transformers
in `pre` and add an explicit policy for each intended effect.

### Update documentation with the implementation

1. Revise [Hooks](../../site-docs/concepts/hooks.md) and
   [Security policies](../../site-docs/concepts/policies.md) together.
   Explain the runtime default and show the missing-label error.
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
   Explain startup policy injection, reload failures and denial errors.
   Update the [project](../../README.md), [Node](../../node/README.md) and
   [Python](../../python/README.md) quickstarts.
4. Add a before-and-after migration to the
   [policy guide](../../site-docs/how-to/policies.md) and
   [upgrade notes](../../site-docs/reference/release-upgrade.md).
   Show a observer-only setup, a policy-only setup and a hook with a separately
   authorized audit write. Explain which enable flags still apply and how
   to grant the minimum required access in server and embedded modes.

## Success criteria

- [ ] Server and embedded tests cover missing labels, audit alone, permission
      on a post-hook or another operation, and a newly registered operation.
      All deny by default. No configuration can clear the requirement.
- [ ] A multi-label permission hook works without an audit hook. Test a
      permission hook declared before a rewrite, multiple permission hooks
      with one denial, and legacy policy chains in both combination modes.
- [ ] For every operation in the nine guest and embedded categories, verify
      the order with recording hooks and a fake executor. An allowed call
      runs pre-hook → policy → executor → post-hook. A policy-only allow
      works. Observer-only and denied calls never reach the executor.
- [ ] Test follow-up operations independently. With permission only to
      connect a WebSocket, guest send, receive and close attempts each
      require their own decision. Runtime cleanup still releases the socket.
- [ ] Without policies, pure computation succeeds and all attempted I/O is denied.
- [ ] Every registered I/O operation in both modes passes shared allow and
      deny tests. New unclassified operations fail closed.
- [ ] An ordinary pre-hook returning true, an executor or a capability alone cannot
      enable I/O. An earlier veto still stops an otherwise allowed request.
- [ ] Missing, invalid, undefined, timed-out and denied decisions produce zero
      calls to the corresponding executor, verified with a recording fake.
- [ ] Each real or virtual execution uses the exact approved input. Retries,
      redirects and nested hook I/O receive independent decisions.
- [ ] Tests cover bootstrap policy loading, remote evaluator access, cycles
      and failed reloads. No startup path grants implicit permission.
- [ ] Migration examples cover the server and embedded APIs, including
      policy-only configurations and hooks that perform their own I/O.
- [ ] Every inventory row maps to documented decisions and tests. Reconcile
      the list against registered operations and service entry points in CI.
- [ ] Run the documented allow and deny examples for server and embedded
      callers. The docs build and link checks pass.

## Next design decision

How should CLI and embedded callers supply the initial in-memory policy?
Compare an inline policy document with a typed host configuration using the
same startup and denial tests.
