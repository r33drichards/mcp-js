# Static UniFFI library and native bindings

The static library is a Linux x86-64 archive for native hosts.
[Link a Swift example](../tutorials/static-uniffi.md),
[generate bindings](../how-to/generate-uniffi-bindings.md) or
[read about static linking](../concepts/static-uniffi.md).
The [embedded runtime limits](embedded-runtime.md) apply to both static and
shared libraries, including the copy of Rust-owned binary buffers.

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

Use the repository script rather than invoking `uniffi-bindgen` directly:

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
