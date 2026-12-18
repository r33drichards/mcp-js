# Static UniFFI library and native bindings

The static library is a Linux x86-64 archive for native hosts.
[Link a Swift example](../tutorials/static-uniffi.md),
[generate bindings](../how-to/generate-uniffi-bindings.md) or
[read about static linking](../concepts/static-uniffi.md).
The [V8 runtime limits](embedded-runtime.md) apply to V8 through both
static and shared libraries. [QuickJS](#embedded-tool-interface) has
separate limits.

## Source crate

| Item | Value |
|---|---|
| Package | `mcp-v8-uniffi` |
| Rust library name | `mcp_v8_uniffi` |
| Crate types | `staticlib`, `rlib` |
| UniFFI version | 0.32.0 |
| Release archive | `libmcp_v8_uniffi.a` |
| Shared library | `libmcp_v8_uniffi.so` from `mcp-v8-uniffi-python` |
| Sandbox probe | `bool mcp_js_v8_sandbox_enabled(void)` with `<stdbool.h>` |
| C link dependencies | `-ldl -lpthread -lm -lrt -lutil -lstdc++` after the archive |

The UniFFI metadata is defined by proc-macro exports in the `server` crate and
linked into the `mcp-v8-uniffi` static archive. The archive includes V8.
`librusty_v8.a` and `src_binding.rs` are inputs for rebuilding the Rust
crates and do not need a separate link step in the application.

The C probe initializes V8 if needed. It returns true only for a full
sandbox reservation. The generated Swift equivalent is
`engine.v8SandboxEnabled()`. A legacy build reports false.

## Generated outputs

| Language | Typical generated files | Native library requirement |
|---|---|---|
| Swift | `server.swift`, `serverFFI.h`, `serverFFI.modulemap` | Can link the static archive directly |
| Kotlin | Kotlin wrapper plus JNA/JNI support files | Requires a platform-loadable native library |
| Python | `server.py` | Loads the matching native library beside the wrapper |
| Ruby | Ruby wrapper | Requires a platform-loadable native library |

The repository generator reads the `server` metadata. With UniFFI 0.32.0,
its Swift wrapper imports `serverFFI`. Use the module name and paths in the
generated files when compiling. A custom generator configuration can change
these names.

## Swift call surface

| Method | Return and behavior |
| --- | --- |
| `Engine.createStateless(heapMemoryMaxMb:executionTimeoutSecs:)` | Throwing factory with `UInt64` limits in MiB and seconds. |
| `Engine.create(config:)` | Throwing factory for a configuration built with `EngineConfigBuilder`. |
| `engine.callTool(name:argumentsJson:sessionId:mcpHeaders:)` | Returns a JSON string or throws a native error. Pass `nil` for absent session and headers. Check the decoded `error` field for guest failures. |
| `engine.close()` | Throws on native failure. The shutdown result includes `alreadyShutdown`. |

## Embedded tool interface

The generated `server` bindings expose a common MCP interface. Use a
matching library and wrapper that both include `EmbeddedRuntime`. The
names here follow the generated Python bindings.

| Operation | Contract |
|---|---|
| `EmbeddedRuntime.quickjs(config)` | Creates a QuickJS engine with its own worker, execution history and artifacts. |
| `EmbeddedRuntime.v8(engine)` | Uses an existing V8 `Engine` with its policies and storage. Keep the engine open while using the adapter. |
| `runtime.list_tools()` | Returns `ToolDefinition` records with `name`, optional `description` and `input_schema_json`. The catalog depends on the engine and grants. |
| `runtime.call_tool(name, arguments_json)` | Takes a JSON object encoded as a string and returns a serialized MCP `CallToolResult`. |
| `runtime.list_tools_async()`, `runtime.call_tool_async(name, arguments_json)` | Asynchronous versions with the same results. |

Decode the returned JSON, check `isError` and read `content`. For
`run_js`, decode the first text block as JSON and check its `error`
field for script failures. Additional blocks can carry artifacts. A
direct downstream call returns the tool's own content. The original V8
`Engine.call_tool` retains its local JSON response format.

### QuickJS

Each `run_js` starts a new context. The engine keeps up to 64 completed
executions and 128 artifact keys in memory. It supports `list_executions`,
`get_execution`, `get_execution_output`, `list_artifacts` and `get_artifact`.
The [guest APIs](wasm-server.md#guest-apis) and
[execution limits](wasm-server.md#limits) apply, including a 32 MiB
heap ceiling and 30-second cooperative deadline. Tool names are limited
to 256 bytes and argument JSON to 256 KiB. The worker runs one call at
a time and accepts up to eight waiting requests. A full queue returns
`EmbeddedError.Operation`. Cancelling a wait cannot undo a dispatched
downstream call.

`QuickJsConfig` takes optional strings. `policy` contains Rego source
defining `data.mcp.wasi.allow`. `servers` contains the
[managed HTTP server array](wasm-server.md#managed-mcp-tools) as JSON
and requires an explicit policy. `init_script` and `pre_run_script`
contain inline JS or TS. The engine reads no `MCP_JS_*` environment
variables and exposes no host filesystem. The [policy inputs](wasm-server.md#policy-inputs)
use empty claims and `caller.transport` of `embedded` for direct calls.

### QuickJS in a Rust host

Import `mcp_js_runtime::{Config, Runtime}` from the `mcp-js-runtime` crate.
The native Rust API works without a generated binding or a Wasm SDK.
The [stock service tutorial](../tutorials/wasm-server.md#embed-quickjs-in-rust)
shows a complete Cargo project.

| Rust API | Contract |
| --- | --- |
| `Runtime::quickjs(config)` | Creates an isolated QuickJS runtime with a worker, history and artifacts. |
| `Runtime::with_tools(config, host)` | Accepts `Arc<dyn ToolHost>` for discovery and invocation through an existing host. Requires a policy and `config.servers == None`. |
| `Runtime::new(backend)` | Uses the supplied implementation of `Backend` for discovery and calls. |
| `list_tools()`, `list_tools_async().await` | Return a `Vec<ToolDefinition>` on success. Each descriptor carries `name`, optional `description` and `input_schema` as a JSON value. |
| `call_tool(name, arguments)`, `call_tool_async(name, arguments).await` | Take a `&str` and a `serde_json::Value` object. The successful value is a complete MCP tool result. Check `isError` and, for `run_js`, parse the JSON in the first text block and check `error`. |

`RuntimeError::Configuration` indicates invalid startup settings.
`RuntimeError::Operation` covers dispatch failures, including a full
worker queue. Cloning a `Runtime` shares the same backend and history.
Construct a new runtime to isolate a caller.

The `ToolHost` trait supplies tools to QuickJS. Its `name()` method
defaults to `"host"`. `list_tools(deadline)` returns a vector of
MCP descriptors, each with `name` and `inputSchema`. The runtime
validates arguments against that schema before calling
`call_tool(name, arguments, deadline)`. Both callbacks receive an
absolute `std::time::Instant`. The host must enforce it during I/O.

`Config` fields are optional strings. The defaults enable local execution,
history and artifacts. `policy`, `servers`, `init_script` and `pre_run_script`
have the same meanings as in `QuickJsConfig`. `modules` takes a JSON object
mapping names to ESM source. `fetch` and `imports` take separate
comma-separated origin lists. `ca_cert` supplies a trusted PEM certificate.
Use only operator-controlled values.

The default `network` Cargo feature includes the HTTP client and
[host tool callbacks](../how-to/rust-runtime.md#reuse-the-applications-tools).
Supplying a tool source requires a Rego policy. Neither tool source grants
general network access to the guest. The `command` feature supports the
standalone executable. The `generate-bindings` feature generates QuickJS C
bindings for targets that require them.

The separate `mcp-js-uniffi` adapter in `mcp-js-runtime/uniffi/` provides
the [QuickJS-only foreign bindings](../how-to/generate-uniffi-bindings.md#generate-quickjs-bindings-without-v8).

### Rust execution API

Use `mcp-js-runtime` 0.25.0 with its default features enabled.
The Rust `Runtime` uses `Submit` and `ExecutionService` for typed requests
and execution records. The generated `EmbeddedRuntime` bindings continue
to expose the [tool interface](#embedded-tool-interface).

| Rust operation | Result on success |
| --- | --- |
| `submit_execution(request)`, `submit_execution_async(request).await` | A new execution ID. `ExecutionRequest` accepts `code`, optional limits, `snapshot`, an input `heap`, an optional `host` and the caller's `call_id`. |
| `get_execution(id)` | `ExecutionDetails` with status, timestamps, error, optional output heap ID and artifact metadata. |
| `list_executions()` | Retained `ExecutionSummary` records. |
| `get_execution_output(id, query)` | A console page with line and byte coordinates. Pass `OutputQuery::default()` for the first page. |
| `wait_execution(id, timeout)` | An `Observation` containing new events, an `ExecutionStatus` and an optional error. This call blocks the observing thread. |
| `preempt_execution(id)` | Wakes the observer and leaves the script running. |
| `cancel_execution(id)` | Requests cancellation. The terminal observation remains available to the waiter. |
| `shutdown_executions()` | Stops accepting typed submissions through this handle and its clones. Signals outstanding executions. |

Wait on IDs submitted through this runtime. A timeout or preemption can
return `Yielded`. The execution deadline still applies. A waiter receives
`Completed`, `Failed` or `Terminated` once. Later waits return `Unknown`.
Reading an observation leaves the execution record and its console pages
available for the duration of the engine's retention policy.
Embedded QuickJS retains up to 64 execution records. It evicts the oldest
finished record first, even when its terminal observation is unread.
Waiting on an evicted ID returns `Unknown`.

| Capability | QuickJS | Native V8 |
| --- | --- | --- |
| Construction | `Runtime::quickjs(config)` or `Runtime::quickjs_with_storage(config, storage)` on a thread-capable host | `Engine::as_runtime()` with the server's `embedded-quickjs` feature |
| Snapshot policy | Set `snapshot: true` or supply an input `heap` to save on success. A custom policy must grant `save_heap` and, for restore, `restore_heap`. | Configure `EngineConfig.heap_store` to save successful executions automatically. Snapshot requests fail when storage is disabled. |
| Snapshot contents | [Data on new global properties](wasm-server.md#heap-snapshots), up to 256 KiB and 4096 graph nodes | [V8 snapshots](embedded-runtime.md) subject to engine profile and memory limits |
| Console | Buffered lines | Indexed console pages |
| Per-execution `ExecutionHost` | Requires an explicit policy, no `Config.servers` and no runtime-wide `ToolHost`. | Requires an authorizing `mcp_tools` policy. The supplied host takes precedence over configured MCP servers. |

V8 makes full console pages available while the script runs and flushes
the remainder on `execution.yield()` and completion. A wait returns up to 1 MiB or 10,000
console lines. Longer lines arrive as successive UTF-8 fragments. Keep
waiting after `Yielded` to drain the remaining output. For exact byte and
line coordinates use `get_execution_output` with a byte offset.

#### Per-execution host callbacks and events

On either engine, `ExecutionRequest.host` accepts an `Arc<dyn ExecutionHost>`
for one typed Rust submission. The guest sees only that host's tools.
Missing tools never fall back to managed servers. The host stays outside
the heap, so a restore uses the new request's grants and callbacks.
The generated UniFFI tool interface and V8's `HostToolRun` channel are
unchanged.

The V8 sandbox checks the registered operations before opening a heap.
This build adds three event operations. To migrate a sandbox heap from
a build without those operations, use the original build to export your
application data, then create a new heap with this build.

| Callback | Contract |
| --- | --- |
| `name()` | Server alias used in `mcp.callTool`. Defaults to `"host"`. |
| `list_tools(ctx)` | Returns the caller's tool descriptors with `name` and `inputSchema`. |
| `call_tool(name, arguments, ctx)` | Receives an authorized call with schema-checked arguments. Returns an MCP tool result as JSON, including any `structuredContent` and `isError`. |
| `notify(message, ctx)` | Receives `execution.notify(value)` immediately, even between waits. Return `true` to consume it. The default `false` queues an `Event::Notify` for the next observation. |

`ExecutionContext` contains the runtime's `execution_id`, the application's
`call_id`, an absolute `deadline` and a shared cancellation signal.
Callbacks must honor the deadline and check `ctx.is_cancelled()` during
pending work. Preemption leaves that work running.
Tool discovery and calls share a budget of 16 requests per execution.
The runtime checks the tool's input schema before dispatch. It limits
arguments to 256 KiB and tool results to 1 MiB. Immediate notifications
count toward the event budget, independently of tool requests.

Both engines expose `execution.emit(value)` for `Event::Text` and
`execution.yield()` to end an observation while the guest continues.
Only console output appears in `get_execution_output`. See
[Supply tools for one execution](../how-to/rust-runtime.md#supply-tools-for-one-execution).

#### Heap storage

Both engines use the same `BlobStorage` trait, also exported as
`server::engine::heap_storage::HeapStorage` in combined builds. For
QuickJS, supply an `Arc<dyn BlobStorage>` that implements `put_immutable`
and `get_bounded`. The default `MemoryHeapStorage` keeps the 64 most
recently saved distinct snapshots. Each engine encodes its own snapshots,
so a saved heap ID must be restored by the same engine type with access
to the same storage namespace. Give mutually untrusted callers separate
QuickJS storage namespaces. Embedded QuickJS treats access to the store
as the caller boundary.

See [Restore a QuickJS heap in a new runtime](../how-to/rust-runtime.md#restore-a-quickjs-heap-in-a-new-runtime)
and [Observe and cancel a running script](../how-to/rust-runtime.md#observe-and-cancel-a-running-script).

### V8 with downstream MCP

`Engine.create_with_mcp(config, servers_json)` opens the engine and
its managed clients. Pass a nonempty JSON array of named HTTP endpoints
or stdio commands. HTTP accepts `name`, `transport: "http"`, `url` and
optional `bearer_token`. Both runtimes require HTTPS or loopback HTTP for
bearer tokens. Stdio accepts `name`, `transport: "stdio"`,
`command`, optional `args` (string array) and `env` (string map).
Close the engine to shut down its clients. See
[Connect an embedded runtime to MCP](../how-to/generate-uniffi-bindings.md#connect-an-embedded-runtime-to-mcp)
for grants and call examples.

## Exported API groups

The generated bindings expose these stable groups:

- Runtime, storage, hardening, WASM, prompt, policy, fetch-auth, capability, and
  upstream MCP configuration records.
- `Engine` construction, capabilities, lifecycle state, and shutdown.
- Tool discovery plus synchronous and asynchronous tool invocation.
- Asynchronous execution submission, status, output pagination, cancellation,
  and listing.
- Session history, heap tags, filesystem labels, push, reset, and merge.
- Typed MCP request headers through `McpRequestHeaders`.

Arbitrary JavaScript code, tool arguments, tool results, schemas, and session
snapshots remain JSON strings because their shapes are not fixed across tools.

## Platform status

| Target | Status | Constraint |
|---|---|---|
| Linux x64, static archive | Sandbox default | Separate glibc and musl builds with a linked reservation check |
| Linux x64, `cdylib` | Sandbox default | Use the matching glibc or musl artifact and host libc |
| Other architectures and operating systems | No sandbox release | Explicit legacy builds require a matching V8 archive and lack the mitigation |
| Generated Kotlin, Python and Ruby wrappers | Generator checks cover all three. The [Python SDK](python-sdk.md) ships in the kit. | Each wrapper needs a compatible loadable library. |

Use `scripts/build-embedded.sh` from the repository root. Follow the
[static link check](../how-to/generate-uniffi-bindings.md#use-an-existing-archive)
on the deployment host. A successful static archive build alone does not
establish shared-library portability on another host.

The Node.js SDK uses the loadable `mcp-v8-uniffi-python` library with generated
Node-API wrappers. See the [Node.js SDK guide](../how-to/native-javascript-sdk.md)
for its Linux x64 glibc and musl packages.

## Generation command

For the combined library, run the repository script from the source root.

```bash
./scripts/generate-uniffi-bindings.sh swift
```

See [Generate native UniFFI bindings](../how-to/generate-uniffi-bindings.md) for
the complete procedure and cross-compilation options.

## Host policy construction

`EngineConfig.policies_json` accepts the server policy map. Do not repeat a
category already supplied via filesystem or MCP configuration. Hosts can
supply source in memory with `inline:js:` or `inline:rego:` followed by source
text in a pre or post entry's URL. The CLI also reads operator-selected
`file://` sources at startup. Guests have no registry management API.

Rust hosts can build chains directly after V8 initialization.

```rust
use server::engine::hooks::{Hook, HookBuilder, HookCaps, LocalJsHookEvaluator};
let observer = LocalJsHookEvaluator::from_source(
    "observe.js".into(), "function pre() { return true }".into(),
    "pre".into(), 5000, vec![],
)?;
let chain = HookBuilder::new("console", HookCaps { input_mutation: false, post: true })
    .pre(Hook::LocalJs(observer))
    .pre(Hook::native(|v| Ok(Some(serde_json::json!({"allow": v["level"] == 0})))))
    .build()?;
```

Install the chain in `IoHooks.console` via `Engine::with_io_hooks`. A Rust host
using `HookRegistry` takes one snapshot per attempt and holds it through post
hooks. Reload builds a replacement before swapping it. Failed builds leave
the previous chain active. Callbacks live as long as their chains and any
direct host work they perform is the embedder's responsibility.

For a complete runtime replacement, Rust hosts can use
`server::bootstrap::RuntimeRegistry::new(base, policies, capabilities)`.
Take `snapshot()` before dispatch and keep the returned engine through completion.
`reload(policies, capabilities)` builds from the base and swaps the configured
engine after validation. Omitted categories lose their old permissions.

The `service` entry in `EngineConfig.policies_json` is compiled before
opening persistent stores. Rust hosts can also supply
`ServiceIo::new(Some(operation_policies))` or `ServiceIo::native(callback)`
to `build_storage_engine_with_service`. For live service updates, keep a
`server::service_io::ServiceRegistry::new(operation_policies)` in the host
and pass its `service_io()` handle to the builder. Call `reload(new_policies)`
or `replace_chain(new_chain)` on the registry. Each service check retains
one evaluator through completion. Failed validation leaves the previous
evaluator active. A guest-only registry reload rejects a `service` entry.
It cannot replace the backing store’s authority.
