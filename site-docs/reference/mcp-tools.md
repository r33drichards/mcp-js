# MCP Tools

> Generated from the built-in MCP tool registry. Do not edit this page by hand.

This page documents the MCP tools exposed by `mcp-v8` itself. Upstream MCP
server stubs are not listed here because they depend on your runtime
configuration.

## Modes

- [Heap+fs mode](#heapfs-mode)
- [Stateless mode](#stateless-mode)

## Heap+fs mode

These tools execute in isolated runs and return output directly.

### Tools

- [`cancel_execution`](#heap+fs-cancel-execution)
- [`delete_heap_tags`](#heap+fs-delete-heap-tags)
- [`fs_label`](#heap+fs-fs-label)
- [`fs_log`](#heap+fs-fs-log)
- [`fs_ls`](#heap+fs-fs-ls)
- [`fs_merge`](#heap+fs-fs-merge)
- [`fs_pull`](#heap+fs-fs-pull)
- [`fs_push`](#heap+fs-fs-push)
- [`fs_reset`](#heap+fs-fs-reset)
- [`get_artifact`](#heap+fs-get-artifact)
- [`get_artifact_upload_url`](#heap+fs-get-artifact-upload-url)
- [`get_execution`](#heap+fs-get-execution)
- [`get_execution_output`](#heap+fs-get-execution-output)
- [`get_heap_tags`](#heap+fs-get-heap-tags)
- [`list_artifacts`](#heap+fs-list-artifacts)
- [`list_executions`](#heap+fs-list-executions)
- [`list_session_snapshots`](#heap+fs-list-session-snapshots)
- [`list_sessions`](#heap+fs-list-sessions)
- [`query_heaps_by_tags`](#heap+fs-query-heaps-by-tags)
- [`run_js`](#heap+fs-run-js)
- [`set_heap_tags`](#heap+fs-set-heap-tags)

### `cancel_execution`
<a id="heap+fs-cancel-execution"></a>

Cancel a running execution. Terminates the V8 isolate; cancellation is terminal — the execution ends with status cancelled and produces no result or heap snapshot. Cancelling an execution that is not running is an error. Returns { ok: true } on success.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `execution_id` | `string` | yes | ID returned by run_js when the execution was submitted. |

### `delete_heap_tags`
<a id="heap+fs-delete-heap-tags"></a>

Delete tags from a heap snapshot (stateful mode only). If keys is provided (comma-separated), only those tag keys are removed. If keys is omitted, all tags are deleted.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `heap` | `string` | yes | Heap snapshot content hash (SHA-256 hex), as returned by a completed run_js execution or query_heaps_by_tags. |
| `keys` | `string | null` | no | Comma-separated tag keys to delete. Omit to delete all tags. |

### `fs_label`
<a id="heap+fs-fs-label"></a>

Create or repoint a filesystem snapshot label to a CA id (hex). Pass an optional `message` (a commit-style note) to record on the reflog entry.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `ca_id` | `string` | yes | Filesystem snapshot content-addressed ID (hex), e.g. the `fs` value returned by run_js or fs_ls/fs_pull. |
| `message` | `string | null` | no | Optional commit-style note recorded on the label's reflog entry (max 4096 bytes). |
| `name` | `string` | yes | Label name to create or repoint. |

### `fs_log`
<a id="heap+fs-fs-log"></a>

Show the reflog (move history) for a filesystem snapshot label, oldest first. Each entry has at, from, to (CA ids), op (create/push/reset/force), and an optional message. Use a `to` value as the ca_id for fs_reset. Pass `limit` to return only the most recent N entries (bounding the scan over long histories).

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `label` | `string` | yes | Filesystem snapshot label name whose reflog (move history) to show. |
| `limit` | `integer | null` | no | Return only the most recent N reflog entries. Omit for the full history. |

### `fs_ls`
<a id="heap+fs-fs-ls"></a>

List filesystem snapshot labels. Returns each label name and its current head CA id (hex).

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |

### `fs_merge`
<a id="heap+fs-fs-merge"></a>

Three-way merge two filesystem snapshots (CA ids) into a new snapshot. Pass `base` — the snapshot both sides diverged from (e.g. the label head you mounted before two runs) — so only paths BOTH sides changed conflict; omit it for a 2-way merge. Text files are merged at line level: edits to different lines of the same file auto-merge cleanly. On success returns the merged snapshot's ca_id (push it to a label separately). On conflict returns status=conflict with, per path: each side's content id (null = absent), kind (text/binary/sqlite/modify-delete), and for text the diff3 conflict `markers` plus unified `diff_ours`/`diff_theirs` so you can resolve at line level (edit the markers, write the file back, push). Set prefer=ours|theirs to auto-resolve remaining conflicts to that side.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `base` | `string | null` | no | CA id (hex) of the snapshot both sides diverged from, so only paths both sides changed conflict. Omit for a 2-way merge. |
| `ours` | `string` | yes | CA id (hex) of one filesystem snapshot to merge (the "ours" side). |
| `prefer` | `string | null` | no | Auto-resolve remaining conflicts to this side: "ours" or "theirs". Omit to get conflict details back instead. |
| `theirs` | `string` | yes | CA id (hex) of the other filesystem snapshot to merge (the "theirs" side). |

### `fs_pull`
<a id="heap+fs-fs-pull"></a>

Resolve a filesystem snapshot label to its current head CA id (hex). Use this as the `fs` argument to run_js to mount it.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `label` | `string` | yes | Filesystem snapshot label name to resolve to its head CA id (see fs_ls). |

### `fs_push`
<a id="heap+fs-fs-push"></a>

Advance a filesystem snapshot label to a CA id (typically the `fs` value returned by a completed run_js execution). Default is reject-and-rebase: pass `expected` (the head you pulled) and the push fails if the label moved since. Set force=true to override, or detach=true to just return the CA id without touching the label. Pass an optional `message` (a commit-style note, max 4096 bytes) to record on the reflog entry.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `ca_id` | `string` | yes | Filesystem snapshot content-addressed ID (hex), e.g. the `fs` value returned by run_js or fs_ls/fs_pull. |
| `detach` | `boolean | null` | no | Return the CA id without touching any label (status=detached). |
| `expected` | `string | null` | no | The label head you pulled (CA id, hex). The push is rejected if the label moved since (reject-and-rebase). Omit only when creating a new label: pushing to an existing label without `expected` is rejected unless force=true. |
| `force` | `boolean | null` | no | Move the label to `ca_id` unconditionally, overriding the reject-and-rebase check (even if it advanced since `expected`, or `expected` was omitted). |
| `label` | `string | null` | no | Label to advance to `ca_id`. Required unless detach=true. |
| `message` | `string | null` | no | Optional commit-style note recorded on the label's reflog entry (max 4096 bytes). |

### `fs_reset`
<a id="heap+fs-fs-reset"></a>

Reset a filesystem snapshot label to an earlier CA id from its reflog (rollback). The CA id must appear in the label's reflog (see fs_log) unless allow_unlogged=true. Pass an optional `message` (a commit-style note) to record on the reflog entry.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `allow_unlogged` | `boolean | null` | no | Allow resetting to a CA id that does not appear in the label's reflog. Default false: the CA id must appear in the reflog (see fs_log). |
| `ca_id` | `string` | yes | Filesystem snapshot content-addressed ID (hex), e.g. the `fs` value returned by run_js or fs_ls/fs_pull. |
| `label` | `string` | yes | Filesystem snapshot label name to reset (rollback). |
| `message` | `string | null` | no | Optional commit-style note recorded on the label's reflog entry (max 4096 bytes). |

### `get_artifact`
<a id="heap+fs-get-artifact"></a>

Fetch an artifact stored by run_js code via the artifact(key, mime, bytes) global. The payload is returned as a content block matching its mime type: image/* as an MCP image block (visible to the model), audio/* as an audio block, UTF-8 payloads as text, and other binary as base64 text. A JSON metadata block (key, mime_type, size_bytes, created_at, execution_id, encoding) comes first.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `key` | `string` | yes | Artifact key, as passed to `artifact(key, mime, bytes)` in JS. |

### `get_artifact_upload_url`
<a id="heap+fs-get-artifact-upload-url"></a>

Get a one-time URL for uploading a file as an artifact over plain HTTP, so the file's bytes never pass through a tool call. Returns { url, method: "PUT", expires_at, max_bytes }: send the raw file as the request body, e.g. `curl -fsS -T ./file '<url>'`. The URL needs no other credentials, works once, and expires (default 10 minutes); max 16 MiB. Afterwards run_js code reads the file with `artifact.get(key)`. If `url` is absent the server has no public URL configured: append the returned `path` to the origin you reach the server at.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `expires_in_secs` | `integer | null` | no | How long the URL stays valid, in seconds (default 600, max 3600). |
| `key` | `string` | yes | Key the uploaded file will be stored under (same key overwrites). |
| `mime_type` | `string | null` | no | Mime type to store, e.g. "application/pdf". When omitted, the upload request's Content-Type is used ("application/octet-stream" if none). |

### `get_execution`
<a id="heap+fs-get-execution"></a>

Get the status and result of an execution. Returns execution_id, status (running/completed/failed/cancelled/timed_out), result (if completed), heap (if stateful), fs (resulting filesystem snapshot CA id, if a mount was attached), error (if failed), started_at, and completed_at.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `execution_id` | `string` | yes | ID returned by run_js when the execution was submitted. |

### `get_execution_output`
<a id="heap+fs-get-execution-output"></a>

Get paginated console output for an execution. Supports two modes: line-based (line_offset + line_limit) or byte-based (byte_offset + byte_limit). If byte_offset is provided, byte mode takes precedence. Response includes both line and byte coordinates for cross-referencing. Use next_line_offset or next_byte_offset from a previous response to resume reading.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `byte_limit` | `integer | null` | no | Maximum number of console-output bytes to return in byte-based mode. |
| `byte_offset` | `integer | null` | no | Byte-based paging: byte offset into the console output to start reading from. If provided, byte mode takes precedence over line mode. Use next_byte_offset from a previous response to resume. |
| `execution_id` | `string` | yes | ID returned by run_js when the execution was submitted. |
| `line_limit` | `integer | null` | no | Maximum number of console-output lines to return in line-based mode. |
| `line_offset` | `integer | null` | no | Line-based paging: one-based console-output line number to start reading from (1 is the first line; the default). Use next_line_offset from a previous response to resume. |

### `get_heap_tags`
<a id="heap+fs-get-heap-tags"></a>

Get tags for a heap snapshot (stateful mode only). Returns a map of key-value tags associated with the given heap content hash.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `heap` | `string` | yes | Heap snapshot content hash (SHA-256 hex), as returned by a completed run_js execution or query_heaps_by_tags. |

### `list_artifacts`
<a id="heap+fs-list-artifacts"></a>

List metadata (key, mime_type, size_bytes, created_at, execution_id) for all artifacts stored via the artifact(key, mime, bytes) global. Use get_artifact to fetch a payload.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |

### `list_executions`
<a id="heap+fs-list-executions"></a>

List all executions known to the server with their status. Returns { executions: [{ execution_id, status, started_at, completed_at }] }; use get_execution for a single execution's result.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |

### `list_session_snapshots`
<a id="heap+fs-list-session-snapshots"></a>

List all log entries for the current session (stateful mode only). Each entry contains the input heap hash, output heap hash, code executed, and timestamp. Use the fields parameter to select specific fields (comma-separated: index,input_heap,output_heap,code,timestamp).

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `fields` | `string | null` | no | Comma-separated fields to include per entry: index, input_heap, output_heap, code, timestamp. Omit for all fields. |

### `list_sessions`
<a id="heap+fs-list-sessions"></a>

List all named sessions (stateful mode only). Returns an array of session names that have been used via REST session fields or the X-MCP-Session-Id header.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |

### `query_heaps_by_tags`
<a id="heap+fs-query-heaps-by-tags"></a>

Query heap snapshots by tags (stateful mode only). Provide a map of key-value pairs to match. Returns all heaps whose tags contain all the specified key-value pairs.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `tags` | `object<string, string>` | yes | Key-value string pairs to match. Returns heaps whose tags contain all of these pairs. |

### `run_js`
<a id="heap+fs-run-js"></a>

run javascript or typescript code in v8

Submits code for **async execution** in stateful MCP mode — returns an execution ID immediately. V8 runs in the background. Use `get_execution` to poll status and result, `get_execution_output` to read console output, and `cancel_execution` to stop a running execution.

TypeScript support is type removal only — types are stripped before execution, not checked. Invalid types will be silently removed, not reported as errors.

params:
- wait (optional, default false): hold this request until execution and snapshot persistence finish. Returns execution status, snapshot ids, and up to 1 MiB of console output (`output`, `output_truncated`) inline with execution_id, even for task-capable clients. Use true on request-scoped runtimes such as Lambda. Set the host timeout above the execution/storage deadline. Waiting is capped at 305 seconds; a wait timeout preserves execution_id and sets wait_timed_out. Do not replay the execution.
- code (optional): the javascript or typescript code to run. Provide either `code` or `file`.
- file (optional): path to a JavaScript/TypeScript file **on the server's own filesystem** to read and execute instead of inline `code`. Provide either `code` or `file`, not both. This is disabled by default: the server must be started with an approving `run_js_file` policy in `--policies-json` (allow specific paths/dirs), otherwise the call is rejected. The path is resolved on the server, not uploaded from the client.
- heap (optional): content hash (SHA-256 hex string) from a previous execution to resume that session, or omit for a fresh session
- heap_memory_max_mb (optional): maximum V8 heap memory in megabytes (minimum: 4, default: 8). Override the server default for this execution.
- execution_timeout_secs (optional): maximum execution time in seconds (1–300, default: 30). Override the server default for this execution.
- tags (optional): a JSON object of key-value string pairs to associate with the resulting heap snapshot. Tags can be used to label, categorize, or annotate heaps for later retrieval. Use get_heap_tags, set_heap_tags, delete_heap_tags, and query_heaps_by_tags to manage tags independently.

returns:
- execution_id: UUID of the submitted execution. Use with get_execution, get_execution_output, and cancel_execution.

Session identity for MCP history tracking comes from the `X-MCP-Session-Id` header during initialization, not from a `session` tool parameter.

#### Workflow

1. Call `run_js(code)` → get `execution_id`
2. Call `get_execution(execution_id)` → check `status` (running/completed/failed/cancelled/timed_out)
3. Call `get_execution_output(execution_id)` → read console output (paginated)
4. When status is "completed", `get_execution` returns the `result` and `heap` (content hash). Use `get_execution_output` to read console output.

#### Console Output

`console.log`, `console.info`, `console.warn`, and `console.error` are fully supported. Output is streamed to persistent storage during execution and can be queried in real-time using `get_execution_output`.

Console output supports two pagination modes:
- **Line mode**: `line_offset` + `line_limit` — fetch N lines starting from line M
- **Byte mode**: `byte_offset` + `byte_limit` — fetch N bytes starting from byte M

Both modes return position info in both coordinate systems for cross-referencing. Use `next_line_offset` or `next_byte_offset` from a previous response to resume reading.

#### Return Values

All code runs as ES modules, which support `import`/`export` declarations and **top-level `await`**. Use `console.log()` to output results, then read them via `get_execution_output`.

eg:

```js
const result = 1 + 1;
console.log(result);
```

After execution completes, `get_execution_output` will return `data: "2\n"`.

To return structured data, JSON-stringify it:

```js
const obj = { a: 1, b: 2 };
console.log(JSON.stringify(obj));
```

Top-level `await` is fully supported:

```js
const resp = await fetch("https://example.com/api");
const data = await resp.json();
console.log(JSON.stringify(data));
```

#### Artifacts (returning images and other non-text content)

Console output is text-only. To return an image — or any other typed payload (audio, CSV, arbitrary binary) — store it as an artifact:

```js
const png = renderChart(); // Uint8Array of PNG bytes
artifact("chart", "image/png", png);
```

- `artifact(key, mime, bytes)` — store an artifact under a caller-chosen key (same key overwrites). `bytes` may be a Uint8Array, TypedArray, ArrayBuffer, or string (UTF-8 encoded). Max 16 MiB per artifact.
- A completed execution lists what it emitted (`key`, `mime_type`, `size_bytes`) in the `artifacts` field of `get_execution`.
- Fetch a payload with the `get_artifact(key)` tool. `image/*` artifacts come back as an MCP image content block — the model can actually see the image — `audio/*` as an audio block, UTF-8 payloads as text, and other binary as base64 text. `list_artifacts` lists everything stored.
- Artifacts persist across executions and are also downloadable raw (no base64) via `GET /api/artifacts/{key}` on the REST API.
- Artifacts also work as input: a file uploaded through a `get_artifact_upload_url` URL (or `PUT /api/artifacts/{key}`) is readable here with `artifact.get(key)` → `{ key, mime_type, size_bytes, created_at, bytes: Uint8Array }` (`null` if the key doesn't exist). `artifact.list()` returns metadata for everything stored.

#### Importing Packages

You can import npm packages, JSR packages, and URL modules using ES module `import` syntax. Packages are fetched from esm.sh at runtime — no installation needed.

- **npm**: `import { camelCase } from "npm:lodash-es@4.17.21";`
- **jsr**: `import { camelCase } from "jsr:@luca/cases@1.0.0";`
- **URL**: `import { pascalCase } from "https://deno.land/x/case/mod.ts";`

Always pin versions for reproducible results. Dynamic `import()` is also supported with top-level `await`.

#### Filesystem Access

When the server is configured with policies, JavaScript code can use an `fs` module providing Node.js-compatible file operations. Every operation is evaluated against a Rego policy before execution.

**Available operations:**
- `await fs.readFile(path, [encoding])` — Read file as a `Uint8Array` (default, Node semantics) or a string (if a text encoding like `"utf8"` is given)
- `await fs.writeFile(path, data)` — Write string or `Uint8Array` to file
- `await fs.appendFile(path, data)` — Append data to file
- `await fs.readdir(path)` — List directory contents
- `await fs.stat(path)` — Get file metadata
- `await fs.mkdir(path, [options])` — Create directory (supports `{recursive: true}`)
- `await fs.rm(path, [options])` — Delete file or directory (supports `{recursive: true}`)
- `await fs.rename(oldPath, newPath)` — Rename or move file
- `await fs.copyFile(src, dest)` — Copy file
- `await fs.createWriteStream(path)` — Open a streaming write handle (`await w.write(chunk)`, `await w.close()`) for large files
- `await fs.exists(path)` — Check if path exists
- `await fs.unlink(path)` — Delete a file

All operations return Promises and are subject to Rego policy evaluation. Policy input includes `operation`, `path`, `destination` (for rename/copy), `recursive` (for mkdir/rm), and `encoding` (for readFile).

#### Limitations

- **No `fetch` or network access by default**: When the server is started with fetch policies configured via `--policies-json`, a `fetch(url, opts?)` function becomes available. `fetch()` follows the web standard Fetch API — it returns a Promise that resolves to a Response object. Use `await` to get the response: `const resp = await fetch(url)`. The response object has `.ok`, `.status`, `.statusText`, `.url`, `.headers.get(name)`, `.text()`, and `.json()` methods (`.text()` and `.json()` also return Promises). Each request is checked against policy before execution. If the server is also configured with `--fetch-header` or `--fetch-header-config`, matching requests may receive static headers or dynamically acquired OAuth client-credentials bearer tokens before policy evaluation. Headers set directly in JavaScript still win. Without fetch policies, there is no network access.
- **No file system access by default**: Filesystem access requires server configuration with policies. See "Filesystem Access" above.
- **No environment variables**: The runtime does not provide access to environment variables.
- **Timers**: `setTimeout` and `clearTimeout` are available. `setInterval` is not; use an awaited loop for periodic work.
- **No DOM or browser APIs**: This is not a browser environment; there is no access to `window`, `document`, or other browser-specific objects.

In stateful mode, each execution returns a SHA-256 content hash for the heap snapshot — pass it back as the `heap` parameter in the next call to resume from that state. Omit `heap` for a fresh heap.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `code` | `string | null` | no | JavaScript or TypeScript code to run. Provide either `code` or `file`, not both (passing both is an error). |
| `execution_timeout_secs` | `integer | null` | no | Maximum execution time in seconds for this execution (1-300, default 30), overriding the server default. |
| `file` | `string | null` | no | Path to a JavaScript/TypeScript file on the server's own filesystem to read and execute instead of inline `code`. Disabled by default: the server must be started with `--allow-run-js-file` or a `run_js_file` policy, otherwise the call is rejected. |
| `fs` | `string | null` | no | Filesystem snapshot to mount at /work: a label name or a CA id (hex), e.g. from fs_ls/fs_pull or a previous execution's `fs` result. Omit to continue this session's filesystem, which is mounted automatically. |
| `heap` | `string | null` | no | Heap snapshot content hash (SHA-256 hex), as returned by a completed run_js execution or query_heaps_by_tags. Omit for a fresh session. |
| `heap_memory_max_mb` | `integer | null` | no | Maximum V8 heap memory in megabytes for this execution (minimum 4, default 8), overriding the server default. |
| `tags` | `object | null` | no | Key-value string pairs to associate with the resulting heap snapshot, for later retrieval via query_heaps_by_tags. |
| `wait` | `boolean` | no | Wait for execution and snapshot persistence before returning. Useful for request-scoped hosts such as Lambda; false preserves asynchronous mode. |

### `set_heap_tags`
<a id="heap+fs-set-heap-tags"></a>

Set or replace tags on a heap snapshot (stateful mode only). Provide a map of key-value string pairs. This replaces all existing tags for the heap.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `heap` | `string` | yes | Heap snapshot content hash (SHA-256 hex), as returned by a completed run_js execution or query_heaps_by_tags. |
| `tags` | `object<string, string>` | yes | Key-value string pairs to set as the heap's tags. Replaces all existing tags. |


## Stateless mode

These tools execute in isolated runs and return output directly.

### Tools

- [`get_artifact`](#stateless-get-artifact)
- [`get_artifact_upload_url`](#stateless-get-artifact-upload-url)
- [`list_artifacts`](#stateless-list-artifacts)
- [`run_js`](#stateless-run-js)

### `get_artifact`
<a id="stateless-get-artifact"></a>

Fetch an artifact stored by run_js code via the artifact(key, mime, bytes) global. The payload is returned as a content block matching its mime type: image/* as an MCP image block (visible to the model), audio/* as an audio block, UTF-8 payloads as text, and other binary as base64 text. A JSON metadata block (key, mime_type, size_bytes, created_at, execution_id, encoding) comes first.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `key` | `string` | yes | Artifact key, as passed to `artifact(key, mime, bytes)` in JS. |

### `get_artifact_upload_url`
<a id="stateless-get-artifact-upload-url"></a>

Get a one-time URL for uploading a file as an artifact over plain HTTP, so the file's bytes never pass through a tool call. Returns { url, method: "PUT", expires_at, max_bytes }: send the raw file as the request body, e.g. `curl -fsS -T ./file '<url>'`. The URL needs no other credentials, works once, and expires (default 10 minutes); max 16 MiB. Afterwards run_js code reads the file with `artifact.get(key)`. If `url` is absent the server has no public URL configured: append the returned `path` to the origin you reach the server at.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `expires_in_secs` | `integer | null` | no | How long the URL stays valid, in seconds (default 600, max 3600). |
| `key` | `string` | yes | Key the uploaded file will be stored under (same key overwrites). |
| `mime_type` | `string | null` | no | Mime type to store, e.g. "application/pdf". When omitted, the upload request's Content-Type is used ("application/octet-stream" if none). |

### `list_artifacts`
<a id="stateless-list-artifacts"></a>

List metadata (key, mime_type, size_bytes, created_at, execution_id) for all artifacts stored via the artifact(key, mime, bytes) global. Use get_artifact to fetch a payload.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |

### `run_js`
<a id="stateless-run-js"></a>

run javascript or typescript code in v8

Executes code and returns the console output directly. Each call runs in a fresh V8 isolate — no state is carried between calls.

TypeScript support is type removal only — types are stripped before execution, not checked. Invalid types will be silently removed, not reported as errors.

params:
- code (optional): the javascript or typescript code to run. Provide either `code` or `file`.
- file (optional): path to a JavaScript/TypeScript file **on the server's own filesystem** to read and execute instead of inline `code`. Provide either `code` or `file`, not both. This is disabled by default: the server must be started with an approving `run_js_file` policy in `--policies-json` (allow specific paths/dirs), otherwise the call is rejected. The path is resolved on the server, not uploaded from the client.
- heap_memory_max_mb (optional): maximum V8 heap memory in megabytes (minimum: 4, default: 8). Override the server default for this execution.
- execution_timeout_secs (optional): maximum execution time in seconds (1–300, default: 30). Override the server default for this execution.

returns:
- output: console output from the execution (everything printed via console.log, console.info, console.warn, console.error)
- error: error message if the execution failed, timed out, or was cancelled

#### Console Output

Use `console.log()` to produce output. `console.info`, `console.warn`, and `console.error` are also supported (with `[INFO]`, `[WARN]`, `[ERROR]` prefixes respectively).

eg:

```js
const result = 1 + 1;
console.log(result);
```

Returns `output: "2"`.

```js
const obj = { a: 1, b: 2 };
console.log(JSON.stringify(obj));
```

Returns `output: '{"a":1,"b":2}'`.

async/await is supported. The runtime resolves top-level Promises automatically.

#### Artifacts (returning images and other non-text content)

Console output is text-only. To return an image — or any other typed payload (audio, CSV, arbitrary binary) — store it as an artifact:

```js
const png = renderChart(); // Uint8Array of PNG bytes
artifact("chart", "image/png", png);
```

- `artifact(key, mime, bytes)` — store an artifact under a caller-chosen key (same key overwrites). `bytes` may be a Uint8Array, TypedArray, ArrayBuffer, or string (UTF-8 encoded). Max 16 MiB per artifact.
- Emitted artifacts are attached directly to this tool's result as content blocks: `image/*` as an MCP image block (the model can actually see the image), `audio/*` as audio, UTF-8 payloads as text, other binary as base64 text. Up to 8 MiB of payloads are attached inline; anything larger stays retrievable via the `get_artifact(key)` tool.
- The result JSON lists each emitted artifact (`key`, `mime_type`, `size_bytes`, `inline`).
- Artifacts also work as input: a file uploaded through a `get_artifact_upload_url` URL is readable here with `artifact.get(key)` → `{ key, mime_type, size_bytes, created_at, bytes: Uint8Array }` (`null` if the key doesn't exist). `artifact.list()` returns metadata for everything stored.

#### Importing Packages

You can import npm packages, JSR packages, and URL modules using ES module `import` syntax. Packages are fetched from esm.sh at runtime — no installation needed.

- **npm**: `import { camelCase } from "npm:lodash-es@4.17.21";`
- **jsr**: `import { camelCase } from "jsr:@luca/cases@1.0.0";`
- **URL**: `import { pascalCase } from "https://deno.land/x/case/mod.ts";`

Always pin versions for reproducible results. Dynamic `import()` is also supported with top-level `await`.

#### Filesystem Access

When the server is configured with policies, JavaScript code can use an `fs` module providing Node.js-compatible file operations. Every operation is evaluated against a Rego policy before execution.

**Available operations:**
- `await fs.readFile(path, [encoding])` — Read file as a `Uint8Array` (default, Node semantics) or a string (if a text encoding like `"utf8"` is given)
- `await fs.writeFile(path, data)` — Write string or `Uint8Array` to file
- `await fs.appendFile(path, data)` — Append data to file
- `await fs.readdir(path)` — List directory contents
- `await fs.stat(path)` — Get file metadata
- `await fs.mkdir(path, [options])` — Create directory (supports `{recursive: true}`)
- `await fs.rm(path, [options])` — Delete file or directory (supports `{recursive: true}`)
- `await fs.rename(oldPath, newPath)` — Rename or move file
- `await fs.copyFile(src, dest)` — Copy file
- `await fs.createWriteStream(path)` — Open a streaming write handle (`await w.write(chunk)`, `await w.close()`) for large files
- `await fs.exists(path)` — Check if path exists
- `await fs.unlink(path)` — Delete a file

All operations return Promises and are subject to Rego policy evaluation. Policy input includes `operation`, `path`, `destination` (for rename/copy), `recursive` (for mkdir/rm), and `encoding` (for readFile).

#### Limitations

- **No `fetch` or network access by default**: When the server is started with fetch policies configured via `--policies-json`, a `fetch(url, opts?)` function becomes available. `fetch()` follows the web standard Fetch API — it returns a Promise that resolves to a Response object. Use `await` to get the response: `const resp = await fetch(url)`. The response object has `.ok`, `.status`, `.statusText`, `.url`, `.headers.get(name)`, `.text()`, and `.json()` methods (`.text()` and `.json()` also return Promises). Each request is checked against policy before execution. If the server is also configured with `--fetch-header` or `--fetch-header-config`, matching requests may receive static headers or dynamically acquired OAuth client-credentials bearer tokens before policy evaluation. Headers set directly in JavaScript still win. Without fetch policies, there is no network access.
- **No file system access by default**: Filesystem access requires server configuration with policies. See "Filesystem Access" above.
- **No environment variables**: The runtime does not provide access to environment variables.
- **Timers**: `setTimeout` and `clearTimeout` are available. `setInterval` is not; use an awaited loop for periodic work.
- **No DOM or browser APIs**: This is not a browser environment; there is no access to `window`, `document`, or other browser-specific objects.

Each execution starts with a fresh V8 isolate — no state is carried between calls.

Parameters:

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `code` | `string | null` | no | JavaScript or TypeScript code to run. Provide either `code` or `file`, not both (passing both is an error). |
| `execution_timeout_secs` | `integer | null` | no | Maximum execution time in seconds for this execution (1-300, default 30), overriding the server default. |
| `file` | `string | null` | no | Path to a JavaScript/TypeScript file on the server's own filesystem to read and execute instead of inline `code`. Disabled by default: the server must be started with `--allow-run-js-file` or a `run_js_file` policy, otherwise the call is rejected. |
| `heap_memory_max_mb` | `integer | null` | no | Maximum V8 heap memory in megabytes for this execution (minimum 4, default 8), overriding the server default. |


## Optional skill authoring

These tools require an agent label and explicit edit permission in the [Skills configuration](config-file.md#skills). Each file has a relative `path` and exactly one of UTF-8 `text` or base64 `blob`.

### `register_skill`

Create a skill on the configured agent label. Returns its URI and revision.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `files` | `array<File>` | yes | Complete initial bundle including SKILL.md. |
| `name` | `string` | yes | Skill directory name, matching the name in SKILL.md. |

### `edit_skill`

Merge a private file overlay into an agent skill. Independent edits merge automatically. Refresh skills/get on conflict.

| Parameter | Type | Required | Description |
| --- | --- | --- | --- |
| `expectedRevision` | `string` | yes | Revision returned by the previous publication or skills/get. |
| `files` | `array<File>` | yes | Files to add or replace atomically. Other files are retained. |
| `uri` | `string` | yes | The full managed SKILL.md URI. |
