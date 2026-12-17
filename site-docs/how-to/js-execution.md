# Running JavaScript & TypeScript

Focused recipes for common execution tasks. These assume the server is running with an HTTP or SSE transport. For the execution model, see [Concepts](../concepts/js-execution.md).

The examples assume the server has a `service` grant and scripts that write
output have a `console` grant. For a local development server install
`policies/service.rego` as `/etc/mcp/service.rego`. It grants stdio, IPv4
loopback listeners, workers and local service storage. Review the listed
operations and restrict access to the server's data directory.

## How to run TypeScript

Pass TypeScript code as the `code` parameter. The server strips type annotations with the SWC transpiler before handing the code to V8. Type stripping needs no extra permissions.

```bash
curl -s -X POST http://localhost:3000/api/exec \
  -H 'Content-Type: application/json' \
  -d '{
    "code": "type Point = { x: number; y: number };\nconst p: Point = { x: 1, y: 2 };\nconsole.log(JSON.stringify(p));"
  }'
```

Plain JavaScript is valid TypeScript and always works. JSX/TSX is **not** supported — code containing JSX is rejected with a parse error, so write plain TypeScript or JavaScript. Angle-bracket type assertions (`<T>value`) are permitted because TSX is disabled.

## Read MCP content in run_js

To let an MCP client use content from a [configured source](mcp-client.md)
in either runtime mode, authorize the source and method on
`surface == "js"` in [`policies.mcp_proxy`](mcp-client.md#control-proxy-access-with-hooks).
For example, a pre hook can check `i.server === "east"` and
`i.method === "resources/read"` alongside the surface and caller.
A configured `service` policy must approve the connection and each
`mcp.proxy` operation.
The worker receives the caller's original transport and verified identity
independently of the headers supplied by the client.

For a local stdio client, these rules allow inspection of one skill and
the files in its static manifest. Adjust the file list to match your source.
Every static file must be readable to see the skill.

```rego
package mcp.proxy

default allow = false

guest if {
    input.surface == "js"
    input.caller.transport == "stdio"
    input.server == "east"
}

allow if {
    guest
    input.operation == "skills/get"
    input.uri == "skill://review/SKILL.md"
}

allow if {
    guest
    input.operation == "resources/read"
    input.uri in {"skill://review/SKILL.md", "skill://review/references/checklist.md"}
}
```

Pass the server alias as the first argument. All URIs and names keep their
original spelling within JavaScript. Use the following code in `run_js`
with the policy above and a console grant.

```js
const skill = await mcp.getSkill("east", "skill://review/SKILL.md")
const { contents } = await mcp.readResource("east", skill.uri)
for (const block of contents) console.log(block.text ?? block.blob)
```

Reading skill metadata fetches no files. Reading a file executes no code.
Access to `mcp.callTool`, `mcp.listTools` and `mcp.servers` requires separate
tool authorization. The content methods are available to MCP `run_js`
executions with a caller context. REST submissions and host-tool callbacks
receive no connected content grant.

| Method on `mcp` | Promise resolves to |
| --- | --- |
| `listResources(server, options?)` | `{resources, nextCursor?}` |
| `listResourceTemplates(server, options?)` | `{resourceTemplates, nextCursor?}` |
| `readResource(server, uri)` | `{contents}` with text or base64 blob blocks |
| `listSkills(server, options?)` | `{skills, nextCursor?}` |
| `getSkill(server, uri)` | The skill, including `frontmatter` and `resources` |
| `listPrompts(server, options?)` | `{prompts, nextCursor?}` |
| `getPrompt(server, name, args?)` | `{description?, messages}` in source order |
| `complete(server, ref, argument, context?)` | `{values, total?, hasMore?}` |

Use `{cursor: page.nextCursor}` on the next list call in the same execution,
with the same method and server. For completion use a reference such as
`{type: "ref/prompt", name: "review"}`, a partial argument such as
`{name: "branch", value: "m"}` and optional context
`{arguments: {repo: "mcp-js"}}`.

All eight methods support a final options object with an `AbortSignal`.
List calls accept the signal alongside their cursor. For example,
`mcp.readResource("east", uri, {signal: controller.signal})` only cancels
that read when you call `controller.abort()`. A rejected request raises
`McpProxyError` with a safe `code`, the MCP `method` and `server`.

An execution can make up to 32 content or interactive tool calls with four in flight at once.
The per-request limit is 64 KiB and the per-response limit is 4 MiB.
The combined byte budget is the smaller of 16 MiB and the execution heap
limit. Restoring a heap reapplies the current grants to saved references.
Download the [TypeScript declarations](../reference/mcp-guest.d.ts) for
editor support.

### Progress and input callbacks

Pass `onProgress` or `onInput` in the last options argument to
`readResource`, `getPrompt` or `callTool`. Each callback belongs to one
Promise and can be asynchronous. Authorize `notifications/progress`
or `elicitation/create` in both the service policy and the `mcp_proxy`
hook on the `js` surface. Interactive tools additionally need the
`mcp_tools` grant and a `tools/call` proxy decision. To withhold direct
tool access from native clients, deny `tools/list` and `tools/call` on
the `mcp` surface. Configure instructional stubs separately.

For example, a read can report progress and decline each question.

```js
const page = await mcp.readResource("east", "memo:insights", {
  onProgress({server, progress, total}) {
    console.log(server, progress, total)
  },
  async onInput({server, inputRequests}) {
    const answers = Object.create(null)
    for (const [key, request] of Object.entries(inputRequests)) {
      console.log(server, request.params.message)
      answers[key] = {action: "decline"}
    }
    return answers
  },
})
```

The default input mode is `form`. Return exactly one response per key.
A form acceptance carries `{action: "accept", content: {language: "en"}}`
with values matching the requested schema. Answer an empty question set
with `{}` to continue a state-only round. Keep secrets out of forms.

Set `inputModes: ["form", "url"]` only if your callback can obtain
approval after displaying the named source and full HTTPS URL. The host
controls navigation. Accepting a URL sends `{action: "accept"}` and the
source decides what happens next. A missing callback or undeclared mode
cannot approve a request.

The proxy keeps the source's continuation state private. Up to ten rounds
share the same 30-second deadline, execution budget and abort signal.
The JS program stays live while a callback runs. No round reruns the
program or retries a tool after a disconnect.

A background `run_js` execution can outlive the client waiting for its
result. Use `cancel_execution` with its execution ID to stop the whole job
and its pending calls. Use the call's abort signal to stop only that
operation.

## How to run a script from a file on the server

Instead of inlining `code`, the `run_js` tool can read a script **from the
server's own filesystem** via the `file` parameter. This is handy when the
server and the agent share a filesystem (e.g. a local stdio server, or scripts
baked into a container).

It is **off by default**. Configure an approving policy for the script path.

```bash
mcp-v8 --heap-store none --bind-host 127.0.0.1 --http-port 3000 \
  --policies-json '{
    "service":{"policies":[{"url":"file:///etc/mcp/service.rego"}]},
    "console":{"pre":[{"url":"inline:js:function pre(i){return {allow:i.level===0}}"}]},
    "run_js_file":{"policies":[{"url":"file:///etc/mcp/run_js_file.rego"}]}
  }'
```

`/etc/mcp/run_js_file.rego`:

```rego
package mcp.run_js_file
default allow = false
allow if {
    input.operation in {"resolve", "read"}
    input.path == "/srv/scripts/report.js"
}
```

Then call `run_js` with `file` instead of `code`:

```json
{
  "tool": "run_js",
  "arguments": { "file": "/srv/scripts/report.js" }
}
```

Provide exactly one of `code` and `file`. The `resolve` decision sees the
requested path before any filesystem lookup. The `read` decision sees the
canonical path. A pre-hook changing the path triggers a fresh resolution
decision. The reader checks the opened descriptor against the effective path.
A post hook on `resolve` receives `{path}`, and a post hook on `read` can
filter `{code}` before execution. See the [`run_js` tool reference](../reference/mcp-tools.md#run_js) and
the [Run JS File flags](../reference/cli-flags.md#run-js-file).

## How to upload a script file to the REST endpoint

`POST /api/exec` also accepts a **raw-body** upload, so a remote client can
upload a script file instead of embedding it in a JSON string: send the file as
the request body with any non-JSON `Content-Type`. Unlike the `run_js` `file`
parameter above, the script **content comes from the client**, so no server
`run_js_file` grant is needed.

```bash
# Upload a file as the raw body
curl -s -X POST http://localhost:3000/api/exec \
  -H 'Content-Type: application/javascript' \
  --data-binary @report.js

# Optional params ride alongside as query-string parameters
curl -s -X POST 'http://localhost:3000/api/exec?execution_timeout_secs=60&session=nightly' \
  -H 'Content-Type: application/javascript' \
  --data-binary @report.js
```

`multipart/form-data` is not supported (it returns `415`); use the raw body as
above. The bundled CLI client reads a local file for you and submits its
contents:

```bash
mcp-v8-cli --url http://localhost:3000 exec --file report.js
```

## How to capture console output

Submit the execution, then read its output with `get_execution_output` (MCP) or
`GET /api/executions/{id}/output` (REST).

**Line-based paging** (default — returns up to 100 lines starting from line 1):

```bash
curl -s "http://localhost:3000/api/executions/{id}/output?line_offset=1&line_limit=50"
```

**Byte-based paging** (when `byte_offset` is provided it takes precedence over line params):

```bash
curl -s "http://localhost:3000/api/executions/{id}/output?byte_offset=0&byte_limit=8192"
```

To page through long output, use `next_line_offset` (or `next_byte_offset`) from the previous response as the offset for the next request, and continue until `has_more` is `false`.

Console methods and their prefixes in the captured text:

| Method | Prefix |
|---|---|
| `console.log(...)` | _(none)_ |
| `console.debug(...)` | _(none)_ |
| `console.trace(...)` | _(none)_ |
| `console.info(...)` | `[INFO] ` |
| `console.warn(...)` | `[WARN] ` |
| `console.error(...)` | `[ERROR] ` |

## How to set a per-call timeout

Pass `execution_timeout_secs` to override the server default (30 s). The value must be 1–300:

**Via the MCP tool (stateful)**:

```json
{
  "tool": "run_js",
  "arguments": {
    "code": "for (let i = 0; i < 1e10; i++) {}\nconsole.log('done');",
    "execution_timeout_secs": 5
  }
}
```

**Via REST**:

```bash
curl -s -X POST http://localhost:3000/api/exec \
  -H 'Content-Type: application/json' \
  -d '{"code": "while (true) {}", "execution_timeout_secs": 5}'
```

When the timeout fires, the V8 isolate is terminated and the execution status becomes `timed_out`. Any console output produced before the termination is still available.

## How to set a per-call memory cap

Pass `heap_memory_max_mb` to override the server default (8 MB). The effective value is clamped to a minimum of 8 MB:

**Via the MCP tool**:

```json
{
  "tool": "run_js",
  "arguments": {
    "code": "const buf = new Uint8Array(32 * 1024 * 1024); console.log('allocated');",
    "heap_memory_max_mb": 64
  }
}
```

**Via REST**:

```bash
curl -s -X POST http://localhost:3000/api/exec \
  -H 'Content-Type: application/json' \
  -d '{"code": "const buf = new Uint8Array(32*1024*1024); console.log(buf.length);", "heap_memory_max_mb": 64}'
```

If the V8 heap exceeds the cap, the isolate is terminated and the execution status becomes `failed` with an error message containing "Out of memory".

## How to return structured results from a script

Scripts have no explicit return value. Serialize data to JSON and log it:

```js
const stats = {
  count: 42,
  labels: ["a", "b", "c"],
};
console.log(JSON.stringify(stats));
```

The consumer reads `data` from the output page and parses the JSON string. For multiple results, log one JSON line per result and parse them individually.

## How to use setTimeout

`setTimeout` and `clearTimeout` are available. `setInterval` is not provided. Because code runs as an ES module, top-level `await` works:

```js
await new Promise(resolve => setTimeout(resolve, 500));
console.log("500 ms elapsed");
```

Long-running periodic work should be modelled as a loop:

```js
for (let i = 0; i < 5; i++) {
  await new Promise(resolve => setTimeout(resolve, 200));
  console.log(`tick ${i}`);
}
```

## How to target a specific heap snapshot (stateful mode only)

Pass a heap content hash in `heap` to resume from a previously saved V8 state:

```json
{
  "tool": "run_js",
  "arguments": {
    "code": "console.log(typeof myVar !== 'undefined' ? myVar : 'not set');",
    "heap": "a3f4b2c1d5e6..."
  }
}
```

Omitting `heap` starts from a fresh isolate. See [Stateful sessions & heap snapshots](../how-to/sessions-and-heaps.md) for how to obtain and manage heap hashes.

## How to tag an output heap (stateful mode only)

Pass `tags` to attach arbitrary key-value metadata to the output snapshot, which you can later query with `query_heaps_by_tags`:

```json
{
  "tool": "run_js",
  "arguments": {
    "code": "globalThis.counter = 1;",
    "tags": {"env": "test", "version": "2"}
  }
}
```

## See also

- [Concepts — execution model](../concepts/js-execution.md)
- [Asynchronous execution & output](../how-to/async-execution.md)
- [Stateful sessions & heap snapshots](../how-to/sessions-and-heaps.md)
