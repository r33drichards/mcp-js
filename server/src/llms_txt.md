# mcp-v8

> A Rust-based MCP (Model Context Protocol) server that runs JavaScript and TypeScript inside a V8 engine. Designed for AI agents that need a sandboxed, stateful JS runtime as a tool.

mcp-v8 exposes a V8 JavaScript runtime as MCP tools. Agents can run JS/TS code, persist V8 heap state between calls (stateful mode), import npm/JSR packages at runtime, and optionally use OPA-gated fetch and filesystem access.

## Source

- GitHub: https://github.com/r33drichards/mcp-js
- Install: `curl -fsSL https://raw.githubusercontent.com/r33drichards/mcp-js/main/install.sh | sudo bash`

## Connecting to this server

- MCP (Streamable HTTP): `POST /mcp` (supports MCP tasks)
- MCP (SSE, legacy): `GET /sse` + `POST /message` (via `--sse-port`; no tasks)
- MCP (stdio): run the binary without `--http-port`
- REST API: `POST /api/exec`, `GET /api/executions/{id}`, etc.
- OpenAPI spec: `GET /api-doc/openapi.json`
- Full docs: `GET /docs`

## MCP Tools

### Core tools

- Stateful MCP: `run_js(code, [file], [heap], [heap_memory_max_mb], [execution_timeout_secs], [tags])` submits async execution and returns `execution_id`; use `get_execution(execution_id)` and `get_execution_output(execution_id, ...)` to poll/read output.
- Stateless MCP: `run_js(code, [file], [heap_memory_max_mb], [execution_timeout_secs])` waits internally and returns `{output, error}` directly.
- `code` vs `file`: pass inline `code`, or `file` to read the script from a path on the server's own filesystem (provide one, not both). `file` is off by default — the server must be started with `--allow-run-js-file` or a `run_js_file` policy.
- Stateful MCP only: `cancel_execution(execution_id)` and `list_executions()`.

### Artifacts (returning images and other non-text content)

- In JS, `artifact(key, mime, bytes)` stores a typed payload (same key overwrites; max 16 MiB; `bytes`: Uint8Array/TypedArray/ArrayBuffer/string).
- `get_artifact(key)` returns the payload as an MCP content block: `image/*` as an image block (visible to the model), `audio/*` as audio, UTF-8 as text, other binary as base64 text.
- `list_artifacts()` lists stored artifact metadata; `get_execution` includes an `artifacts` field with what that execution emitted.
- `get_artifact_upload_url(key, mime_type?, expires_in_secs?)` returns a one-time URL: `PUT` the raw file to it (`curl -T file '<url>'`, no other credentials) to store it as an artifact without sending bytes through a tool call.  JS reads it with `artifact.get(key)` (`{ key, mime_type, size_bytes, created_at, bytes: Uint8Array }` or `null`) and `artifact.list()`.
- Stateless `run_js` attaches emitted artifacts inline to its result (up to 8 MiB), and also exposes `get_artifact`/`get_artifact_upload_url`/`list_artifacts`.

### Additional tools (stateful mode only)

- `run_js` gains extra params: `heap` (SHA-256 to resume from), `session` (human-readable session name), `tags` (key-value metadata for the heap snapshot).
- `list_sessions()` — List all named sessions.
- `list_session_snapshots(session, [fields])` — Browse execution history for a session.
- `get_heap_tags(heap)` — Get tags for a heap snapshot.
- `set_heap_tags(heap, tags)` — Set tags on a heap snapshot.
- `delete_heap_tags(heap, keys)` — Delete tag keys from a heap snapshot.
- `query_heaps_by_tags(tags)` — Find heap snapshots matching tag criteria.

## MCP Tasks (long-running tool calls)

This server natively supports the MCP **tasks** extension
(`io.modelcontextprotocol/tasks`, SEP-2663) via rmcp. The server advertises
the extension under `capabilities.extensions` in the `initialize` result. A
client that declares the same extension in its own capabilities
(`capabilities.extensions["io.modelcontextprotocol/tasks"] = {}`) gets task
execution for `run_js`:

```
1. tools/call { name: "run_js", arguments: {...} }
   → result = { resultType: "task", task: { taskId, status: "working", ... } }

2. tasks/get { taskId }    → current task state (working → completed/failed/
                             cancelled); a completed task carries the tool's
                             result inline
3. tasks/cancel { taskId } → requests cooperative cancellation; the task
                             settles as cancelled
```

This is ideal for long-running `run_js` calls: the client gets an immediate
`taskId` instead of a blocked connection, then polls. Clients that do not
declare the tasks extension get a synchronous result, exactly as before.
Tasks work over both the Streamable HTTP and stdio transports.

## Typical agent workflow

```
Stateful mode:

1. run_js({ code: "console.log(1 + 1);" })
   → { execution_id: "abc-123" }

2. get_execution({ execution_id: "abc-123" })
   → { status: "completed", result: null, heap: "sha256..." }

3. get_execution_output({ execution_id: "abc-123" })
   → { data: "2\n", total_lines: 1 }

Stateless mode:

1. run_js({ code: "console.log(1 + 1);" })
   → { output: "2\n" }
```

In stateful mode, pass the returned `heap` hash back to `run_js` to resume that V8 state. For MCP session history, send `X-MCP-Session-Id` instead of a `session` tool parameter.

## JavaScript features

- TypeScript (type removal via SWC — not type-checked)
- ES modules, top-level `await`
- `console.log/info/warn/error` → readable via `get_execution_output`
- `artifact(key, mime, bytes)` → return images or any typed payload; fetch via `get_artifact` (images arrive as MCP image blocks)
- npm/JSR/URL imports via esm.sh (requires `--allow-external-modules`)
- WebAssembly (`WebAssembly.Module`, `WebAssembly.Instance`)
- Optional `fetch()` (OPA-gated, web-standard Fetch API)
- Optional fetch header injection via `--fetch-header` / `--fetch-header-config` (static headers or OAuth client-credentials bearer tokens)
- Optional `fs` module (OPA-gated, Node.js-compatible)
- Optional pre-loaded WASM globals
- The operator may configure pre-run scripts that execute before your code: an init script that runs once per heap lineage (its `globalThis` assignments persist in the heap) and/or a pre-run script that runs before every execution

## Limitations

- No `setTimeout` / `setInterval`
- No DOM / browser APIs
- No environment variable access
- External imports disabled by default (enable with `--allow-external-modules`)
- `fetch()` requires `--policies-json`
- `fs` requires `--policies-json`

## REST API quick reference

| Method | Path | Description |
|--------|------|-------------|
| POST | /api/exec | Submit JS code for async execution (JSON body, or a raw-body file upload with a non-JSON Content-Type) |
| GET | /api/executions | List all executions |
| GET | /api/executions/{id} | Get execution status + result |
| GET | /api/executions/{id}/output | Read paginated console output |
| POST | /api/executions/{id}/cancel | Cancel a running execution |
| GET | /api/artifacts | List stored artifact metadata |
| GET | /api/artifacts/{key} | Download raw artifact bytes (Content-Type = stored mime) |
| PUT | /api/artifacts/{key} | Upload raw bytes as an artifact (mime = request Content-Type) |
| PUT | /api/artifact-uploads/{token} | Upload raw bytes to a one-time URL from `get_artifact_upload_url` (no bearer auth) |
| GET | /api-doc/openapi.json | OpenAPI 3.0 spec |
| GET | /docs | Full documentation |
| GET | /llms.txt | This file |

## MCP Resources

When connecting via MCP, the following resources are available via `resources/list` and `resources/read`:

| URI | Description |
|-----|-------------|
| `docs://readme` | Full README (Markdown) |
| `docs://llms-txt` | This llms.txt (Markdown) |
| `docs://openapi` | OpenAPI 3.0 spec (JSON) |
| `docs://tools` | MCP tool list (JSON) |
