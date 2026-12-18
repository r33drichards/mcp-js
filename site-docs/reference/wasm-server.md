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
| `wasmer run --net <binary> -- --worker` | WASIX only. Polls the shared [job queue](#background-jobs) and executes jobs until stopped. Requires volume settings and a mount. |
| `wasmer run --net <binary> -- --worker-once` | WASIX only. Processes at most one queued job and exits. Uses the same settings and mount. |
| `wasmer run --net <binary> -- --recover-jobs` | WASIX only. [Offline recovery](../how-to/wasm-server.md#recover-after-a-worker-crash) after stopping all writers. Reports `failed`, `cancelled` and `reservations` counts. |
| `wasmer package build --check .` | Checks the package manifest and module. |

The binary selects CGI mode when its first argument is `--cgi` or
`REQUEST_METHOD` is set. Wasmer 7.1.0 includes a local WCGI runner.
Wasmer 7.6 supports WCGI on Edge.

## HTTP endpoints

| Method and path | Request | Response |
|---|---|---|
| `GET /`, `GET /health` | Public | `200` with `{"status":"ok","endpoint":"/mcp"}` |
| `POST /mcp` | One MCP JSON-RPC message | `200` with JSON-RPC result or error. Notifications receive an empty `202`. |
| `POST /api/exec` | A `run_js` arguments object | `200` with a synchronous result or `202` with a [queued job](#background-jobs) for `wait: false`. |
| `POST /api/executions/{id}/cancel` | `{}` or empty body | `200` with `{"ok":true}` for an accepted cancellation request. Requires background jobs. |
| `GET /api/executions` | No body | `200` with an `executions` array of visible summaries. Requires volume history. |
| `GET /api/executions/{id}` | Execution ID in the path | `200` with [execution metadata](#execution-history). Requires volume history. |
| `GET /api/executions/{id}/output` | ID in the path and optional [pagination parameters](#execution-history) in the query string | `200` with one page of console output. Requires volume history. |
| `GET /api/artifacts` | No body | `200` with an `artifacts` array of [stored metadata](#stored-artifacts). Requires artifact storage on a volume. |
| `GET /api/artifacts/{key}` | Percent-encoded artifact key in the path | `200` with raw bytes, the artifact's MIME type, `Content-Disposition: attachment` and `X-Content-Type-Options: nosniff`. Requires artifact storage on a volume. |

All POST routes require `Content-Type: application/json`. All routes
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
| `wait` | Boolean | Defaults to `true`. Set to `false` to queue a [background job](#background-jobs) on WASIX. |
| `snapshot` | Boolean | Defaults to `false`. Set to `true` to save a [heap snapshot](#heap-snapshots) on success. Requires WASIX and history. |
| `heap` | String | Optional. Restore a snapshot by its 64-character lowercase hexadecimal SHA-256 digest and save again on success. Requires WASIX and history. |

The host can [prepare each run](../how-to/wasm-server.md#prepare-each-run)
with inline initialization and pre-run scripts. QuickJS evaluates the
initialization module, pre-run module and submitted module in order in
the same fresh context. Restoring a snapshot skips initialization and
still runs the pre-run module. Each can import modules, use top-level `await`
and share values through `globalThis`. The same policy, deadline, heap
and output limits cover all three. A setup exception or unhandled promise
rejection stops the run and identifies the failed stage in `error`.

## Results and artifacts

The synchronous result has `output` (captured console text), optional
`error` (script or execution failure) and optional `artifacts` (array).
When history is enabled, the result includes a random UUID v4 in
`execution_id`. Saving a snapshot adds its digest in `heap`.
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
as text, with Base64 for bytes that aren't valid UTF-8. The original
response includes these payloads even with storage disabled.

## Stored artifacts

Stdio defaults to in-memory storage for the life of the process. WCGI
defaults to storage off. [Volume storage](../how-to/wasm-server.md#keep-artifacts-across-requests)
persists across restarts and HTTP requests. Artifact storage is independent
of execution history. Reusing a key replaces the caller's stored value
atomically. A later script error or history eviction leaves successful
writes in place.

Metadata contains `key`, `mime_type`, `size_bytes`, `created_at` and,
when available, the `execution_id` of the last writer. Access uses the
same [caller identity](#execution-history) as history and the current
[artifact policy](#policy-inputs).

| Interface | Result when storage is enabled |
|---|---|
| MCP `list_artifacts` with `{}` | An `artifacts` array in the first text block. Metadata only, sorted by key. |
| MCP `get_artifact` with `{"key":"stock"}` | First block contains metadata plus `encoding`. The next block carries the payload. `image` and `audio` denote Base64 media blocks. `utf-8` and `base64` denote text blocks. |
| JavaScript `artifact.list()` | Array of visible metadata, sorted by key. |
| JavaScript `artifact.get(key)` | Metadata with `bytes` as a `Uint8Array`, or `null` if the key is missing. |

Disabling storage removes these MCP tools and guest methods. The
`artifact(key, mime, data)` function remains available for inline output.
The Wasm builds accept artifact writes from scripts only.

## Execution history

Stdio defaults to in-memory history for the latest 64 runs in one
process. WCGI defaults to history off. Both support a dedicated
[history volume](../how-to/wasm-server.md#keep-execution-history-across-requests).
Volume history has 64 slots across all callers, assigned in the order
that requests reserve them. A new record can replace a finished run.
Active jobs are never evicted.
With history off, the server omits `execution_id` and the three MCP
history tools. Direct calls to forwarded tools produce no local
execution record.

`list_executions` takes `{}` and returns an `executions` array, newest
first. Each visible summary has `execution_id`, `status`, `started_at`
and `completed_at`. The two lookup tools take `execution_id` exactly as
returned (a lowercase, hyphenated UUID v4). All three return JSON in
`result.content[0].text`. The equivalent REST lookups take the ID in
the path and return the JSON object directly. On HTTP, `/mcp` and
REST can read each other's records.

- `get_execution` returns `execution_id`, `status`, `started_at`,
  `completed_at`, `error`, `artifacts` metadata and `heap` (a snapshot
  digest or null). The `result` and `fs` fields are null. Synchronous runs
  finish as `completed`, `failed` or `timed_out`.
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

## Background jobs

WASIX accepts `wait: false` when `MCP_JS_JOBS=volume` and
`MCP_JS_EXECUTIONS=volume` are set. The response is
`{"execution_id":"<uuid>","status":"queued"}`. A [separate worker](../how-to/wasm-server.md#run-background-jobs)
must share the gateway's private `/executions` mount with atomic exclusive
file creation and rename. Queued records contain submitted code and verified claims
until the worker takes the job or the caller cancels it. The worker
rechecks policy and JWT expiry before running the code.

The worker compares the gateway's `MCP_JS_` settings for `POLICY`, `FS`,
`INIT_SCRIPT`, `PRE_RUN_SCRIPT`, `MODULES`, `SERVERS`, `FETCH`,
`IMPORTS`, `CA_CERT` and `ARTIFACTS` with its own. Any difference,
including an unset value on one side, fails the job.

Use `get_execution` to poll and `get_execution_output` for partial logs.
Active states are `queued`, `running` and `cancelling`, with `completed_at`
null. Terminal states are `completed`, `failed`, `timed_out` and `cancelled`.
`cancel_execution` takes `{"execution_id":"<uuid>"}` and returns `{"ok":true}`.
Cancellation is cooperative. An in-flight operation can finish and any
effects persist. Workers never replay a job after dispatch.

## Heap snapshots

WASIX stores snapshots with their originating execution in stdio memory
or on `/executions`. Restoring requires the same caller and a retained
snapshot. Each restore starts an independent branch. Find the digest in
the synchronous result or in `get_execution` after the run finishes.

QuickJS saves data reachable from new own properties of `globalThis`,
including aliases, cycles, `Date`, `BigInt`, `Map`, `Set` and typed arrays.
Stacks and module-local bindings are outside the snapshot. Unsupported
values such as closures, native bindings and accessors fail the save.
Restoration loads data without rerunning the original code.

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
| `MCP_JS_ARTIFACTS` | `off` disables storage. `volume` stores payloads and metadata on a dedicated writable mount at `/artifacts`. | In memory on stdio, off on WCGI. |
| `MCP_JS_INIT_SCRIPT` | Inline JS or TS module evaluated once per run unless restoring a snapshot, up to 256 KiB. File references such as `@file` are unsupported. | Unset |
| `MCP_JS_PRE_RUN_SCRIPT` | Inline JS or TS module evaluated after initialization or restore and before submitted code, up to 256 KiB. File references are unsupported. | Unset |
| `MCP_JS_MODULES` | JSON object mapping exact import names to JavaScript ESM source, up to 256 KiB. `node:`, `init.js`, `pre_run.js` and `run_js.js` are reserved. | Bundled modules only |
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
| `MCP_JS_JOBS` | `volume` enables background jobs and cancellation. Requires `MCP_JS_EXECUTIONS=volume` and a worker. Set `off` to disable. | Off |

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
| `bearer_token` | Optional downstream token without the `Bearer ` prefix. Requires HTTPS or loopback HTTP. 1–8,192 printable ASCII bytes excluding spaces. Treat the entire setting as a secret. |
| `oauth` | Optional client credentials with `issuer`, `client_id`, `client_secret` and optional `scope` and `resource`. The issuer, token endpoint and downstream `url` require HTTPS outside loopback. Omit `bearer_token` when using OAuth. |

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
| `list_executions` | No extra fields. Each returned summary also requires `get_execution` approval for its ID. |
| `get_execution`, `get_execution_output` | `execution_id` for the requested record. Each lookup has a separate grant. |
| `cancel_execution` | `execution_id` of the caller's job. |
| `save_heap` | No extra fields. Required for both `snapshot: true` and `heap`. |
| `restore_heap` | `heap` digest to restore. |
| `module` | `specifier`. Remote imports also supply `referrer`, `specifier_type` (`url`, `npm` or `jsr`), `url`, `url_parsed` and `method`. |
| `fetch` | `method`, `url`, `url_parsed`, `data_length` |
| `filesystem` | `operation`, absolute `path` |
| `artifact` | `operation` is `write` (with `key`, `mime` and `data_length`), `list`, `meta` or `read` (both with `key`). Listing requires `list`. Both `list_artifacts` and `get_execution` filter metadata by `meta`. Fetching a payload requires `meta` and `read`. |
| `entropy` | `operation` is `getRandomValues` or `randomUUID`. `out_length` gives the requested number of bytes, 16 for a UUID. |
| `mcp_tools` | `operation` is `list_servers`, `list_tools` (with `server_name`, empty for all) or `mcp_call_tool` (with `server`, original `tool` and `arguments`). Both call paths require `mcp_call_tool` approval. |
| `mcp_proxy` | Direct access only. `surface: "mcp"`, `server`, `caller` and matching `method` and `operation`. `tools/list` checks the source first, then each original `name`. `tools/call` checks the original `name` and `arguments`. |

`url_parsed` contains `scheme`, `host`, `port`, `path` and `query`.
`caller.transport` is `stdio` or `http` for the command and `embedded`
for [in-process calls](uniffi-bindings.md#embedded-tool-interface).
Verified JWT strings `iss` and `sub` supply `caller.issuer` and
`caller.subject` when present.

## Guest APIs

Both builds support top-level await, promises, console output, timers,
`structuredClone`, text encoding and decoding, `atob`, `btoa`, URL APIs,
Web Streams, `Headers`, `Request`, `Response`, `Blob`, `File` and `FormData`.
Exact registered module names take precedence over remote resolution.

`URLPattern` supports string and component patterns, base URLs, `ignoreCase`,
`test()` and `exec()`. The normalized JSON input and base URL together
can use at most 8,192 bytes per operation.

`crypto.getRandomValues` accepts integer typed arrays up to 65,536 bytes.
`crypto.randomUUID()` returns a random UUID. Both require `entropy`
approval when a policy is configured. `crypto.subtle` supports SHA-1,
SHA-256, SHA-384 and SHA-512 digests and HMAC with those hashes. HMAC
supports raw key import, signing, verification and raw export of
extractable keys. Hashing and HMAC require no entropy grant.

### Node compatibility

The 26 registered `node:` names implement subsets of Node APIs. The
module policy applies to each imported dependency. For example, importing
`node:crypto` also needs permission to import `node:buffer`.

- `node:assert`, `node:assert/strict`, `node:buffer`, `node:console`, `node:diagnostics_channel`, `node:events`, `node:path`, `node:perf_hooks`
- `node:querystring`, `node:stream`, `node:stream/web`, `node:timers`, `node:timers/promises`, `node:url`, `node:util`, `node:util/types`
- `node:process` has an empty environment and a working directory of `/`.
- `node:fs` and `node:fs/promises` require file access.
- `node:crypto` supports hashing, HMAC, random bytes, UUIDs, `timingSafeEqual` and Web Crypto. Random operations use the entropy policy.
- `node:module` exposes `builtinModules` and `isBuiltin`. It provides no `require` loader.
- `node:os` describes the virtual WASI guest. `node:path/posix` and `node:path/win32` select the corresponding path conventions.
- `node:string_decoder` covers UTF-8, UTF-16LE, hexadecimal, ASCII, Latin-1, Base64 and Base64URL. `node:stream/consumers` exports `blob`, `arrayBuffer`, `buffer`, `text` and `json`.

### Filesystem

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
| WASIX heap snapshot | 256 KiB encoded and 4,096 graph nodes. |
| Inline artifacts | 16 keys and 256 KiB raw data per call. Key 1–256 bytes. MIME `type/subtype` up to 128 printable ASCII bytes without spaces. |
| Stored artifacts | 128 distinct keys per stdio process or across all callers on a volume. At most 256 KiB each. A full store allows replacements only. |
| Artifact operations | 128 guest operations per run, including writes. |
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
| HTTP request | `400` invalid body, execution ID, artifact key, pagination or protocol version, `404` unknown path, `405` wrong method, `413` oversized request, `415` wrong media type. |
| HTTP access | `401` missing or bad bearer token, `403` Origin present or REST policy denial, `503` invalid authentication configuration, invalid REST policy or unavailable history or artifact storage. |
| MCP request | `-32700` invalid JSON, `-32600` invalid message, `-32601` unknown method, `-32602` unknown tool, invalid arguments or unsupported continuation. |
| MCP execution | `-32003` execution or lookup denied, `-32001` direct call denied, `-32603` configuration, storage or transport failure. |
| Execution, snapshot or artifact lookup | `-32004` over MCP or `404` over REST for an unknown ID or key, an evicted record or another caller's data. |
| WASIX job cancellation | `-32602` over MCP or `409` over REST if the job already finished. |
| Guest JavaScript | Denied operations throw. A downstream tool result with `isError: true` throws `McpToolError` with `serverName`, `toolName` and `result`. A direct call returns the error result to the MCP client. |

See the [first run tutorial](../tutorials/wasm-server.md),
[server setup guide](../how-to/wasm-server.md),
[fetch and imports guide](../how-to/wasix-network.md),
[managed tools guide](../how-to/wasix-mcp.md) and
[execution model](../concepts/wasm-server.md).
