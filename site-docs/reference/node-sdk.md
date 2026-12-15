# Node.js SDK reference

`@wholelottahoopla/mcp-js-node` is an ES module with TypeScript declarations.
The native packages target Node.js 22+ on Linux x64 with glibc 2.39+ or
musl. The [HTTP client](../install/github-release-packages.md#typescript-http-client)
uses a different package.

## Engine and configuration

| API | Contract |
| --- | --- |
| `Engine.createStateless(heapMemoryMaxMb, executionTimeoutSecs)` | Creates a stateless engine. Pass BigInts in the ranges `16n`–`4096n` MiB and `1n`–`300n` seconds. Pure computation needs no policy. |
| `Engine.create(config)` | Accepts the record from `new EngineConfigBuilder().limits(limits).build()`. Build limits with `ExecutionLimitsBuilder`. |
| `.policiesJson(json)` | Sets the host-controlled policy map on the configuration builder. Guest console and host tool calls require separate grants. |
| `engine.v8SandboxEnabled()` | Returns a boolean for the linked V8 reservation. |
| `engine.callTool(name, argumentsJson, sessionId, mcpHeaders)` | Blocks the calling thread and returns a JSON string. Use `undefined` for absent session ID and headers. |
| `engine.callToolAsync(...)` | Same arguments and JSON contract, returned as a promise. |
| `engine.invokeTool(request)` | Accepts a native request built with `ToolCallRequestBuilder` and returns a promise for JSON text. |
| `engine.dispose()` | Closes the engine and releases the native handle. Repeated disposal is safe. |

For `run_js`, encode `{ code: "..." }` with `JSON.stringify` and parse the
result once. Check `error` even if the promise resolved. `output` contains
permitted console text. A native failure can throw or reject the promise.

## ToolRuntimeBuilder

Each setter returns a new builder. Start with `new ToolRuntimeBuilder(engine)`
and keep the returned builder when chaining settings.

| Method | Contract |
| --- | --- |
| `.server(name)` | Sets a nonempty guest-visible registry name. |
| `.tools(registry)` | Replaces the tool registry. |
| `.registerTool(name, tool)` | Adds one named handler with `description`, `inputSchema` and `run(args, signal)`. |
| `.stubs(enabled)`, `.stubPrefix(prefix)` | Configure discovery stubs. The default name is `runjs__SERVER__TOOL`. |
| `.maxPayloadBytes(bytes)` | Sets the limit per serialized request or reply. Defaults to 256 KiB, accepts integers from 1 through 4,294,967,295. |
| `.build()` | Validates the configuration and returns the bound tool runtime. |

## Bound tool runtime

| Method | Result |
| --- | --- |
| `runtime.listTools()` | Discovery stubs describing available tools. |
| `runtime.stubInstructions(name, args)` | Instructions for calling the original tool from guest JavaScript, or `undefined` for an unknown stub. |
| `runtime.runJs(code, signal?)` | Promise for a parsed result. Check `status`, `error` and `output` directly. |

Each run gets its own channel for up to 32 host calls. The payload cap
counts serialized UTF-8 bytes. It is separate from the guest ArrayBuffer
budget. The host-tool wrapper requires an engine without heap snapshots.
The request's registry supplies the complete tool catalog even when the
engine has connected servers.

[Node.js tutorial](../tutorials/node-package.md) ·
[Configure a registry](../how-to/native-javascript-sdk.md) ·
[Execution and cancellation](../concepts/node-sdk.md) ·
[Runtime limits and overhead](embedded-runtime.md)
