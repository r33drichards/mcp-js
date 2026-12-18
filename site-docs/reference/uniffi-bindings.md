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

### Live cells in Rust

The default `network` feature exposes `mcp_js_runtime::cells`. Its
`CellSession: Send + Sync` trait supports `start`, `wait`, `is_finished`,
`preempt`, `terminate`, `snapshot` and `shutdown`. The QuickJS `Session`
implementation requires threads, including on `wasm32-wasmer-wasi`.
The current V8 adapter and UniFFI bindings expose the tool interface only.
V8's own execution IDs, cancellation and configured heaps remain available.

- Each session allows 8 workers and up to 64 unconsumed cells.
- `wait` returns new `Text` and `Notify` events up to the next boundary.
  The per-cell limit is 256 KiB or 4096 events, including explicit yields.
  A terminal result is consumed once. Further waits return `Unknown`.
- Each cell has fresh globals. The shared JSON store accepts up to 1024
  keys and 256 KiB. Writes are visible as soon as `store` succeeds and
  survive cancellation. Missing keys return `undefined` from `load`.
- `Session::restore` accepts this store. Live workers, tool calls and
  engine heaps are outside the snapshot. WASIX server snapshot IDs and
  V8 heap IDs are specific to their respective engines.

See [Observe a live session](../how-to/rust-runtime.md#observe-a-live-session).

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
