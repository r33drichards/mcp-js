# How-to guides

These are **task-oriented** recipes for getting specific things done, organized by
feature. Server guides assume a running server. For
end-to-end, build-something-real walkthroughs, see the
[Tutorials](../tutorials/overview.md) instead.

## Embedded libraries

- [Embed the Node.js SDK](native-javascript-sdk.md) and register a host tool.
- [Embed the Python SDK](python-sdk.md) and handle errors and permissions.
- [Embed JavaScript in Rust](rust-runtime.md) and reuse the application's existing tools.
- [Generate native UniFFI bindings](generate-uniffi-bindings.md) and verify a static link.
- [Connect an embedded runtime to MCP](generate-uniffi-bindings.md#connect-an-embedded-runtime-to-mcp) with QuickJS or V8.
- [Measure and upgrade an embedded runtime](embedded-runtime.md) and recover saved state.

## Guides by feature

- [Run the WebAssembly server locally or on Wasmer Edge](wasm-server.md).
- [Connect and forward downstream MCP tools on WASIX](wasix-mcp.md).
- [Enable fetch and remote imports on WASIX](wasix-network.md).
- [Running JavaScript & TypeScript](js-execution.md) — run TS, capture output, set per-call limits.
- [Stateful sessions & heap snapshots](sessions-and-heaps.md) — resume heaps, tag and query snapshots, name sessions.
- [Heap storage backends](storage-backends.md) — use local FS, S3, S3 + cache, or stateless.
- [Asynchronous execution & output](async-execution.md) — submit/poll, paginate output, cancel runs.
- [Transports: stdio, HTTP, SSE](transports.md) — configure each transport for clients.
- [Network access with fetch](fetch.md) — enable fetch, inject static and OAuth headers.
- [Filesystem access](filesystem.md) — enable and restrict file I/O.
- [Serve skills over MCP](skills.md) — share a directory or snapshot, enable agent edits and recover from a conflict.
- [Subprocess execution](subprocess.md) — enable and restrict command execution.
- [WebAssembly modules](wasm-modules.md) — load modules and set memory caps.
- [ES module imports](module-imports.md) — enable and gate external imports.
- [Calling upstream MCP servers](mcp-client.md) — connect stdio/SSE servers, control stubs.
- [Security policies (OPA/Rego)](policies.md) — gate each capability with OPA or Rego.
- [OS sandboxing (--sandbox-manifest)](os-sandbox.md) — confine the whole process with a nono capability manifest (Landlock/Seatbelt).
- [Authentication (JWT/JWKS)](authentication.md) — enable JWKS verification, use Keycloak.
- [Clustering & replication (Raft)](clustering.md) — configure nodes, join, load-balance.

- [Metadata backends](metadata-backends.md) — configure SQLite or DynamoDB independently of blobs.
- [Development validation](development-validation.md) — cached builds, fault replay, and filesystem benchmarks.

## See also

- [Concepts](../concepts/overview.md) — the reasoning behind these tasks.
- [Reference](../reference/overview.md) — every flag, tool, and API field.

## Scheduler and HTTP functions

- [Stop scheduled work](stop-scheduled-work.md) — disable, cancel, and investigate uncertain outcomes.
- [Update and retire HTTP handlers](manage-http-functions.md) — conditional revisions and safe retries.
- [Deploy and test scheduler/HTTP on NixOS](scheduler-http-nixos.md) — module setup and VM checks.
