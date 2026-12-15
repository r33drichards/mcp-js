# Running JavaScript & TypeScript

An explanation of how mcp-v8 executes JavaScript and TypeScript: the V8 isolate model, TypeScript transpilation, console capture, timers, and enforcement of memory and timeout limits.

## The V8 isolate model

mcp-v8 embeds V8 through [`deno_core`](https://crates.io/crates/deno_core). Every call to `run_js` creates a fresh V8 runtime — a `JsRuntimeForSnapshot` in stateful mode or a `JsRuntime` in stateless mode. Code is loaded as an **ES module** (a unique `file:///main_<uuid>.js` URL for each execution, including after heap restore) so top-level `await` works without any wrapper.

Isolates do not share memory. Any JavaScript state that must survive across calls must be captured in a **heap snapshot** (stateful mode). In stateless mode the isolate and all its state are discarded when the execution finishes.

A Tokio semaphore limits simultaneous active isolates to `--max-concurrent-executions` (default: logical CPU count). Calls that arrive while the semaphore is full are queued, not rejected.

## Embedded runtime overhead

The [Node.js SDK, Python SDK and static UniFFI library](../install/embedded-libraries.md)
share the sandboxed engine. Converting a Rust-owned buffer into a guest typed
array allocates V8 storage and copies the bytes. A calculation that stays in
JavaScript does not incur this transfer. The standalone server keeps its
own V8 build. See [runtime limits and measured overhead](../reference/embedded-runtime.md)
for the glibc and musl results and the limits of in-process isolation.

## TypeScript transpilation

Before code reaches V8, the function `strip_typescript_types()` parses it with the SWC TypeScript parser configured with `TsSyntax { tsx: false }`. The transformation pipeline applies the resolver, the TypeScript type-strip transform (`strip`), hygiene normalization, and a fixer pass, then emits plain JavaScript.

JSX/TSX is intentionally **not** supported: the pipeline only strips TypeScript types and does not transform JSX, so source containing JSX elements fails fast with a TypeScript parse error rather than emitting code V8 cannot run. With JSX disabled, angle-bracket type assertions (`<T>value`) are permitted alongside the `as` form.

Pure JavaScript passes through the same pipeline unchanged — it is valid TypeScript.

Type errors are **not** reported. Only syntax errors (malformed TypeScript tokens) cause a transpilation failure, which is surfaced as a `failed` execution with a message of the form `TypeScript parse error: ...`.

## Console capture

The sandbox replaces `globalThis.console` with a custom object backed by the Rust op `op_console_write`. Server-configured console output is buffered into 256 KiB blob pages, with
ordered descriptors in the selected sled, SQLite, or DynamoDB metadata store.
Raw inline storage constructors retain 4 KiB pages. It is never written to stdout or stderr, which would corrupt the JSON-RPC stream in stdio mode.

The six available console methods and the prefixes they add:

| Method | Prefix in captured output |
|---|---|
| `console.log` | _(none)_ |
| `console.debug` | _(none)_ |
| `console.trace` | _(none)_ |
| `console.info` | `[INFO] ` |
| `console.warn` | `[WARN] ` |
| `console.error` | `[ERROR] ` |

Arguments are formatted: string values are used as-is; all other values are passed through `JSON.stringify`. Multiple arguments are joined with a single space. A `\n` is appended to every call. At execution end, any remaining buffered bytes are flushed; publication failures
are surfaced rather than silently storing the bytes in another backend.

The captured output is read back through `get_execution_output` (MCP) or `GET /api/executions/{id}/output` (REST), both of which support line-based and byte-based pagination.

## Timers

`setTimeout(callback, delayMs)` and `clearTimeout(id)` are provided. They are backed by `tokio::time::sleep` via the async Rust op `op_timer_sleep`. The delay is clamped to 0 ms minimum. Timer IDs are sequential integers starting at 1. A cancelled timer's callback is never called.

`setInterval` is not available. Periodic work should use a loop with `await`-ed `setTimeout` calls.

Because code runs as an ES module inside `deno_core`'s event loop (`run_event_loop`), timer callbacks and other async continuations resolve correctly without any special configuration.

## Memory limits

A per-isolate memory cap is enforced at two independent levels:

1. **V8 heap limit** — `v8::CreateParams::heap_limits(0, max_bytes)` caps V8's garbage-collected heap.
2. **Array buffer allocator** — a custom bounded allocator (`BoundedAllocatorState`) tracks all off-heap allocations (TypedArrays, WASM linear memory) against the same byte budget.

When the isolate approaches the configured limit, a `near_heap_limit_callback` fires: it sets an OOM flag, calls `terminate_execution()` on the isolate handle, and returns double the current limit (a required V8 idiom to give the engine time to unwind). After the isolate terminates, the error is classified by inspecting the OOM flag:

> Out of memory: V8 heap limit exceeded. Try increasing heap_memory_max_mb.

Set the deployment ceiling with `--heap-memory-max` in MiB. V8 requires at least 16 MiB, so the default flag value of 8 gives an effective ceiling of 16 MiB. A caller can use `heap_memory_max_mb` to request less memory. The server clamps the request between 16 MiB and the effective deployment ceiling before reading a snapshot or starting V8.

## Timeout enforcement

Execution runs on a Tokio blocking thread (`spawn_blocking`) to avoid blocking the async runtime. A `tokio::select!` races that blocking task against a sleep future of `execution_timeout_secs` duration. When the sleep wins:

1. `terminate_execution()` is called via the isolate's thread-safe handle.
2. The blocking task is joined to allow the isolate to unwind cleanly.
3. The execution record is marked `timed_out`.

The server default is 30 seconds. Both `--execution-timeout` and the per-call `execution_timeout_secs` accept 1–300 seconds. A call uses the smaller of its request and the configured ceiling.

## Stateful vs. stateless execution paths

The two paths share the same TypeScript transpilation, console capture, timer injection, and enforcement logic. They diverge at the runtime type and heap lifecycle:

- **Stateless** — uses `JsRuntime`. No snapshot is loaded before execution; no snapshot is taken after. The isolate is discarded on completion.
- **Stateful** — uses `JsRuntimeForSnapshot`. If a `heap` parameter is given, the stored snapshot is loaded as the `startup_snapshot` before execution. After execution, `runtime.snapshot()` captures the full V8 heap into a byte buffer, which is wrapped with a SHA-256 checksum and written to heap storage. The content hash of the new snapshot becomes the `heap` field of the completed execution record.

A snapshot mutex serializes all stateful executions on a single server node, because `JsRuntimeForSnapshot` is not re-entrant.

The diagram below traces a stateful `run_js` call end-to-end:

```mermaid
sequenceDiagram
    participant C as Caller (MCP / REST)
    participant S as Async task
    participant BT as Blocking thread (V8)
    participant HS as Heap storage

    C->>S: run_js(code, heap?)
    S->>S: strip_typescript_types (SWC)
    S->>S: register execution_id (status: running)
    S->>HS: load snapshot for heap hash (if provided)
    S->>BT: spawn_blocking → execute_stateful()
    Note over BT: JsRuntimeForSnapshot<br/>inject console / timers / capabilities<br/>harden sandbox<br/>execute_module(code)<br/>run_event_loop<br/>flush console buffer<br/>take snapshot
    BT-->>S: (output="", snapshot_bytes, content_hash)
    S->>HS: put(content_hash, snapshot_bytes)
    S->>S: registry.complete(execution_id, heap=content_hash)
    S-->>C: {execution_id}
```

For stateless calls, the heap load/save steps are absent and `JsRuntime` + `execute_stateless()` are used instead.

## Sandbox hardening

Console capture neutralizes the direct print paths, including
`__bootstrap.core.print`, so sandbox output does not corrupt stdio. Additional
hardening is opt-in through the `--harden-*` flags (all default to off):

1. Replaces `op_get_proxy_details`, `op_memory_usage`, and `op_is_terminal` with no-ops to prevent information leakage.
2. Freezes `Deno.core.ops` so user code cannot replace or intercept any op.
3. Deletes `globalThis.__bootstrap`, which exposes internal deno_core event-loop hooks and primordials.
4. Deletes `globalThis.SharedArrayBuffer` and `globalThis.Atomics` to remove a prerequisite for Spectre-style timing attacks.

`op_print` (the deno_core internal print op) is neutralized to route through the console capture op rather than writing directly to stdout, which would corrupt the JSON-RPC protocol stream.

## Pre-run scripts

After hardening and before the submitted code, up to two operator-configured scripts run as ES modules, in order:

1. `--init-script` — only when the isolate lacks the `globalThis.__mcpV8InitDone` marker (fresh isolates, and restored heaps that never ran it). On success the marker is set, so a stateful heap lineage runs it once.
2. `--pre-run-script` — on every execution, including snapshot-restored isolates.

The full order on a fresh isolate is: inject capabilities → harden sandbox → marker-gated init script → pre-run script → user code. On a snapshot-restored isolate the injection/hardening steps are already baked into the heap, so only the scripts and user code run. A script error fails the execution with an `init script failed:` / `pre-run script failed:` prefix. See [How-to — pre-run scripts](../how-to/pre-run-scripts.md).

## See also

- [How-to — execution recipes](../how-to/js-execution.md)
- [Asynchronous execution & output](../concepts/async-execution.md)
- [Stateful sessions & heap snapshots](../concepts/sessions-and-heaps.md)
