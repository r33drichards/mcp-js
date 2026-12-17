# WASI and WASIX server reference

Both packages run the MCP server as a WebAssembly command. Each `run_js`
call starts a fresh QuickJS context. The [native WebAssembly module
API](../concepts/wasm-modules.md) covers loading guest modules into V8.

## Packages and commands

Both server ZIPs on [GitHub Releases](https://github.com/r33drichards/mcp-js/releases)
contain `LICENSE` and the `wasm/` package directory. The
corresponding `.zip.sha256` file records the SHA-256 digest and ZIP
filename. See [download and verification](../how-to/wasm-server.md#download-a-package).

| Release archive | Binary under `wasm/target/wasm32-wasip1/release/` | Host requirements |
|---|---|---|
| `mcp-js-wasi.zip` | `mcp-js.wasm` | WASI Preview 1. No socket or DNS access. |
| `mcp-js-wasix.zip` | `mcp-js-wasix.wasm` | Wasmer with WASIX sockets. Outbound connections require host network permission. |

| Invocation from the package's `wasm/` directory | Behavior |
|---|---|
| `wasmer run -e stdio .` or `wasmer run <binary>` | One JSON-RPC message per line. Stdio trusts the launching client and requires no bearer token. |
| `wasmer run -e serve .` or `wasmer run .` | Default entry point on a WCGI host. The runner supplies the HTTP request and starts one instance per request. |
| `wasmer package build --check .` | Checks the package manifest and module. |

The binary selects CGI mode when its first argument is `--cgi` or
`REQUEST_METHOD` is set. Wasmer 7.1.0 includes a local WCGI runner.
Wasmer 7.6 supports WCGI on Edge.

## HTTP endpoints

| Method and path | Request | Response |
|---|---|---|
| `GET /`, `GET /health` | Public | `200` with `{"status":"ok","endpoint":"/mcp"}` |
| `POST /mcp` | One MCP JSON-RPC message | `200` with JSON-RPC result or error. Notifications receive an empty `202`. |
| `POST /api/exec` | A `run_js` arguments object | `200` with a synchronous execution result. Includes `execution_id` when history is enabled. |
| `GET /api/executions/{id}` | Execution ID in the path | `200` with [execution metadata](#execution-history). Requires volume history. |
| `GET /api/executions/{id}/output` | ID in the path and optional [pagination parameters](#execution-history) in the query string | `200` with one page of console output. Requires volume history. |

Both POST routes require `Content-Type: application/json`. All routes
except `/` and `/health` require `Authorization: Bearer <token>`
and reject requests carrying `Origin`.
All HTTP responses set `Cache-Control: no-store`.

MCP over stdio and HTTP supports `initialize`, `server/discover`, `ping`,
`tools/list` and `tools/call`. The negotiated versions are `2024-11-05`,
`2025-03-26`, `2025-06-18` and `2025-11-25` (default). The HTTP server
issues no session ID and serves no event stream.

## Execution arguments

These are the only fields accepted in `tools/call`'s `params.arguments`
for `run_js` and in the body of `POST /api/exec`.

| Field | Type | Default and range |
|---|---|---|
| `code` | String, required | Inline JavaScript or TypeScript. SWC strips types without type-checking. |
| `heap_memory_max_mb` | Nonnegative integer | 32 MiB. Effective range 16–32 MiB. Values that overflow the byte conversion fail. |
| `execution_timeout_secs` | Integer | 30 seconds. Accepts 1–300, capped at 30. |

## Results and artifacts

The execution result has `output` (captured console text), optional
`error` (script or execution failure) and optional `artifacts` (array).
When history is enabled, the result includes a random UUID v4 in
`execution_id`. The call always waits for the script to finish.
**Check the execution result for `error` even on HTTP 200 or MCP success.**
Output collected before a failure can still be present.

`console.log` joins arguments with spaces and supports format strings.
`console.info`, `console.warn` and `console.error` add `[INFO]`, `[WARN]`
and `[ERROR]` prefixes to the same output. Logging an error alone
leaves the script running. A write that would exceed 256 KiB fails
the run and preserves earlier writes.

| Transport | Result location | Artifact payload |
|---|---|---|
| MCP `run_js` | JSON string in `result.content[0].text` | One subsequent content block per artifact, in metadata order. |
| REST | Response JSON object | `data` on each artifact entry. |

`artifact(key, mime, data)` accepts a string, `ArrayBuffer` or buffer view.
Reusing a key replaces the entry and moves it to the end. Each entry has
`key`, `mime_type`, `size_bytes`, `inline: true` and `encoding` (`utf-8` or
`base64`). Image and audio blocks always use Base64. Other data travels
as text, with Base64 for bytes that aren't valid UTF-8. Artifact
payloads live only in the original response.

## Execution history

Stdio defaults to in-memory history for the latest 64 runs in one
process. WCGI defaults to history off. Both support a dedicated
[history volume](../how-to/wasm-server.md#keep-execution-history-across-requests).
Volume history has 64 slots across all callers, assigned in the order
that requests reserve them. A new record can replace an older one.
With history off, the server omits `execution_id` and the two MCP
lookup tools. Direct calls to forwarded tools produce no local
execution record.

Both lookup tools take `execution_id` exactly as returned (a lowercase,
hyphenated UUID v4) and return JSON in `result.content[0].text`. The
equivalent REST routes take the same ID in the path and return the JSON
object directly. On HTTP, `/mcp` and REST can read each other's records.

- `get_execution` returns `execution_id`, `status` (`completed`, `failed`
  or `timed_out`), `started_at`, `completed_at`, `error` and `artifacts`
  metadata. The native `result`, `heap` and `fs` fields are null.
- `get_execution_output` returns `execution_id`, `status`, `data`,
  `has_more`, `start_line`, `end_line`, `next_line_offset`, `total_lines`,
  `start_byte`, `end_byte`, `next_byte_offset` and `total_bytes`.

Supply optional pagination parameters as tool arguments or REST
query parameters. Use the next offset in the same mode while `has_more`
is true.

| Parameter | Meaning |
|---|---|
| `line_offset` | First line to read. Positive integer, defaults to 1. |
| `line_limit` | Maximum lines per page. Positive integer, defaults to 100, capped at 10,000. |
| `byte_offset` | First byte to read. Nonnegative integer starting at 0. When present, selects byte mode and overrides line parameters. |
| `byte_limit` | Maximum bytes per page in byte mode. Positive integer, defaults to 4,096, capped at 1 MiB. |

Each console write adds a newline. Line mode and inline `output` remove
the final separator. Byte mode includes it and uses an exclusive
`end_byte`. For `console.log("tea")` the first line is `"tea"`, while
the first four bytes are `"tea\n"`. Splitting a multibyte UTF-8 character
can produce a replacement character in `data`. Use line mode to preserve
characters.

Lookup requires the original caller's identity and any applicable
[policy grant](#policy-inputs). JWT identity uses the verified issuer and
nonempty subject. Shared tokens and JWTs without a nonempty subject
require the same bearer token. Stdio records are separate from HTTP
records.

## Environment variables

Settings are supplied by the host. The native server's configuration file
and CLI policy flags do not apply.

| Variable | Meaning when set | Default |
|---|---|---|
| `MCP_JS_TOKEN` | Shared HTTP bearer token, at least 32 bytes after trimming whitespace. | HTTP execution unavailable without another auth mode. |
| `MCP_JS_JWKS` | Local JSON Web Key Set with RSA signing keys and unique, nonempty `kid` values. Up to 100 keys and 1 MiB. | Unset |
| `MCP_JS_ISSUER` | Exact JWT `iss` string. | Unset |
| `MCP_JS_AUDIENCE` | Required JWT `aud` value, matched against a string or array. | Unset |
| `MCP_JS_POLICY` | Rego v1 source with entry point `data.mcp.wasi.allow`. | Host settings govern access. Managed MCP is disabled. |
| `MCP_JS_EXECUTIONS` | `off` disables history. `volume` stores execution records on a dedicated writable mount at `/executions`. | In memory on stdio, off on WCGI. |
| `MCP_JS_MODULES` | JSON object mapping exact import names to JavaScript ESM source, up to 256 KiB. `node:` and `run_js.js` are reserved. | Bundled modules only |
| `MCP_JS_FS` | `memory` for scratch files per call, `read` or `readwrite` for a host mount at `/data`. Mounted data is shared across callers. | Disabled |

Setting **any** of the three JWT variables selects JWT authentication
and requires all three. An invalid configuration disables shared-token
fallback. Verification requires an RS256 signature, matching `kid`, issuer,
audience and unexpired `exp`. It checks `nbf` when present with no clock
skew allowance. Key rotation requires updating the host configuration.

### WASIX settings

| Variable | Meaning when set | Default |
|---|---|---|
| `MCP_JS_FETCH` | Comma-separated exact origins for guest `fetch()`. | Disabled |
| `MCP_JS_IMPORTS` | Comma-separated exact origins for remote static and dynamic imports, including dependencies. | Disabled |
| `MCP_JS_CA_CERT` | One additional trusted PEM CA certificate for HTTPS. | Public WebPKI roots |
| `MCP_JS_SERVERS` | JSON array of 1–16 downstream MCP servers, at most 64 KiB. Also requires `MCP_JS_POLICY`. | Disabled |

## Managed MCP tools

Each `MCP_JS_SERVERS` entry accepts the following fields. Unknown fields
invalidate the configuration. The host keeps credentials and session
headers separate for each server. Managed operations require no
`MCP_JS_FETCH` or `MCP_JS_IMPORTS` grant.

| Field | Contract |
|---|---|
| `name` | Required unique alias matching `[a-z][a-z0-9-]*`, at most 125 bytes. |
| `transport` | Required literal `"http"` for Streamable HTTP. |
| `url` | Required full HTTP or HTTPS endpoint, without embedded credentials or a fragment. |
| `bearer_token` | Optional downstream token without the `Bearer ` prefix. 1–8,192 printable ASCII bytes excluding spaces. Treat the entire setting as a secret. |

| Guest API | Return value |
|---|---|
| `mcp.servers` | Synchronous array of configured aliases, sorted by name. |
| `mcp.listTools(server?)` | Synchronous array of `{server, name, description, inputSchema}`. An omitted server selects all sources. Unknown aliases throw. |
| `await mcp.callTool(server, tool, args?)` | Completed MCP tool result with `content`, `isError` and optional `structuredContent`. Arguments default to `{}`. Interactive options are unsupported. |

**Direct forwarding** exposes `server__tool` in `tools/list` and accepts
the downstream tool's arguments in `tools/call`. A direct call requires
both `mcp_proxy` and `mcp_tools` approval. The original name must
match `[A-Za-z0-9_.-]+`. The qualified name has a 128-character limit
and the prefix `runjs__` is reserved. Direct listings skip unavailable
sources. Both call paths exclude duplicate names on a source, app-only
tools and invalid schemas. Tools need an object input schema. Schemas
that require fetching external references are skipped. The host validates
arguments and declared structured output locally. It keeps text, image and audio blocks and
removes private metadata.

The downstream client accepts JSON and finite SSE replies to HTTP POSTs.
Each execution or direct request has its own sessions and cached catalogs.
The host attempts to delete negotiated sessions at completion. A lost
reply can leave a call's outcome unknown. The host never retries a tool call.

## Policy inputs

With a policy configured, only a boolean `true` permits an operation.
The host's grants remain the upper bound. Every decision includes
`input.capability` and `input.claims` (verified JWT claims or `{}`).

| `input.capability` | Additional fields |
|---|---|
| `run_js` | `code_bytes` before compilation |
| `get_execution`, `get_execution_output` | `execution_id` for the requested record. Each lookup has a separate grant. |
| `module` | `specifier`. Remote imports also supply `referrer`, `specifier_type` (`url`, `npm` or `jsr`), `url`, `url_parsed` and `method`. |
| `fetch` | `method`, `url`, `url_parsed`, `data_length` |
| `filesystem` | `operation`, absolute `path` |
| `artifact` | `operation: "write"`, `key`, `mime`, `data_length` |
| `mcp_tools` | `operation` is `list_servers`, `list_tools` (with `server_name`, empty for all) or `mcp_call_tool` (with `server`, original `tool` and `arguments`). Both call paths require `mcp_call_tool` approval. |
| `mcp_proxy` | Direct access only. `surface: "mcp"`, `server`, `caller` and matching `method` and `operation`. `tools/list` checks the source first, then each original `name`. `tools/call` checks the original `name` and `arguments`. |

`url_parsed` contains `scheme`, `host`, `port`, `path` and `query`.
`caller.transport` is `stdio` or `http`. Verified JWT strings `iss` and
`sub` supply `caller.issuer` and `caller.subject` when present.

## Guest APIs

Both builds support top-level await, promises, console output, timers,
`structuredClone`, text encoding and decoding, `atob`, `btoa`, URL APIs,
Web Streams, `Headers`, `Request`, `Response`, `Blob`, `File` and `FormData`.
Exact registered module names take precedence over remote resolution.

The bundled Node compatibility modules implement subsets of these APIs.

- `node:assert`, `node:assert/strict`, `node:buffer`, `node:console`, `node:diagnostics_channel`, `node:events`, `node:path`, `node:perf_hooks`
- `node:querystring`, `node:stream`, `node:stream/web`, `node:timers`, `node:timers/promises`, `node:url`, `node:util`, `node:util/types`
- `node:process` has an empty environment and a working directory of `/`.
- `node:fs` and `node:fs/promises` require file access.

When enabled, `fs`, `fs.promises` and `node:fs/promises` expose
`readFile`, `writeFile`, `mkdir`, `stat` and `readdir`. The `Sync` variants
are available on `fs` and `node:fs`. Reads return `Uint8Array` by default
or text with `utf8`. Writes accept strings or `Uint8Array`. Paths must
be clean, absolute and under `/data`.

## Network behavior

WASIX origin grants match the scheme, host and effective port. Wildcards,
credentials, non-root paths, queries and fragments are invalid in grants.
HTTPS verifies the certificate chain and server name.

- `fetch()` supports GET, HEAD, POST, PUT, PATCH, DELETE and OPTIONS. The
  host buffers responses, controls framing headers and never follows
  redirects. `redirect: "manual"` returns the redirect response.
- Remote modules require a 2xx response containing UTF-8 ESM. The loader
  resolves relative dependencies, sets `import.meta.url` and strips types
  from `.ts` and `.mts` files. The `npm:` and `jsr:` prefixes resolve via
  `https://esm.sh/` and `https://esm.sh/jsr/`. Both require an import grant
  for `https://esm.sh`.

## Limits

| Resource | Limit |
|---|---|
| Request and captured console output | 256 KiB each. Execution diagnostics are truncated to 4,096 bytes. |
| Execution history | 64 runs in memory per stdio process or 64 slots per volume. Up to 2 MiB of serialized data per volume record. |
| Inline artifacts | 16 keys and 256 KiB raw data per call. Key 1–256 bytes. MIME `type/subtype` up to 128 printable ASCII bytes without spaces. |
| Files | 128 operations per call. 256 KiB per transfer, 1 MiB combined reads and writes, 256 names per listing. |
| Paths | 1,024 bytes, up to 16 components below `/data`, 255 bytes per component. |
| WASIX network | 16 exchanges per invocation shared by fetch, imports and MCP, including initialization, notifications, discovery pages, calls and cleanup. |
| HTTP exchanges | URL 8,192 bytes. Upload 256 KiB. Response body 1 MiB. Serialized fetch header pairs 16 KiB. Response headers 32 KiB. |
| Downstream discovery | 256 tools and 1 MiB across pages per source. Combined downstream listing 1 MiB. |
| Downstream deadline | Guest execution deadline or 30 seconds for direct requests. Best-effort session deletion gets up to 250 ms of remaining time. |

The QuickJS limits are cooperative. Host memory and wall-clock limits
must cover the whole Wasm instance, compilation, blocking host calls and
DNS resolution.

## Errors

| Surface | Signal |
|---|---|
| HTTP request | `400` invalid body, execution ID, pagination or protocol version, `404` unknown path, `405` wrong method, `413` oversized request, `415` wrong media type. |
| HTTP access | `401` missing or bad bearer token, `403` Origin present or REST policy denial, `503` invalid authentication configuration, invalid REST policy or unavailable history storage. |
| MCP request | `-32700` invalid JSON, `-32600` invalid message, `-32601` unknown method, `-32602` unknown tool, invalid arguments or unsupported continuation. |
| MCP execution | `-32003` execution or lookup denied, `-32001` direct call denied, `-32603` configuration, storage or transport failure. |
| Execution lookup | `-32004` over MCP or `404` over REST for an unknown ID, an evicted record or another caller's record. |
| Guest JavaScript | Denied operations throw. A downstream tool result with `isError: true` throws `McpToolError` with `serverName`, `toolName` and `result`. A direct call returns the error result to the MCP client. |

See the [first run tutorial](../tutorials/wasm-server.md),
[server setup guide](../how-to/wasm-server.md),
[fetch and imports guide](../how-to/wasix-network.md),
[managed tools guide](../how-to/wasix-mcp.md) and
[execution model](../concepts/wasm-server.md).
