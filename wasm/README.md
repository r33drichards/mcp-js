# Run mcp-js on WASI or Wasmer Edge

Run JavaScript and TypeScript through MCP over stdio, authenticated HTTP
(`POST /mcp`), or REST (`POST /api/exec`). Each `run_js` call
starts a fresh QuickJS context. Stdio retains [execution history](#execution-history)
and [artifacts](#artifacts) in memory by default. Configure separate
volumes for persistence on HTTP or across restarts. WASIX also supports
[background jobs](#background-jobs-on-wasix) and [heap snapshots](#heap-snapshots-on-wasix).
The native V8 and WASI builds share execution and artifact interfaces,
console pagination,
program preparation, SWC type stripping, execution limits and the
console and timer wrappers.

For Rust applications, use the `mcp-js-runtime` crate in the top-level
`mcp-js-runtime/` directory of a source checkout. It builds natively
without a Wasm SDK. The ZIPs contain standalone commands. See the
[Rust tutorial](https://r33drichards.github.io/mcp-js/tutorials/wasm-server/#embed-quickjs-in-rust)
and [native UniFFI interface](https://r33drichards.github.io/mcp-js/reference/uniffi-bindings/#embedded-tool-interface).

## Get the module

Choose a [GitHub Release](https://github.com/r33drichards/mcp-js/releases)
that lists the ZIP you need and its matching `.zip.sha256` file under
**Assets**. Both are public downloads.

| Package | Host | Network |
| --- | --- | --- |
| `mcp-js-wasi.zip` | Standard WASI Preview 1 | No sockets |
| `mcp-js-wasix.zip` | Wasmer with WASIX sockets | Opt-in [fetch and imports](#fetch-and-remote-imports-on-wasix) and [managed MCP tools](#managed-mcp-tools-and-forwarding-on-wasix) |

Download both files into an empty directory. For example, verify WASIX
with `sha256sum -c mcp-js-wasix.zip.sha256` on Linux or
`shasum -a 256 -c mcp-js-wasix.zip.sha256` on macOS. When the check
reports `OK`, extract the ZIP and enter `wasm/`. Each package has its
own `wasmer.toml` and binary. You can skip compilation.

To build from a checkout, install Rust with rustup, a host C toolchain and
[WASI SDK 35](https://github.com/WebAssembly/wasi-sdk/releases/tag/wasi-sdk-35).
CI uses Rust 1.100.1. Set `WASI_SDK` to the extracted SDK directory.

```sh
cd wasm
rustup target add wasm32-wasip1
export WASI_SDK=/absolute/path/to/wasi-sdk
export CC_wasm32_wasip1="$WASI_SDK/bin/clang"
export AR_wasm32_wasip1="$WASI_SDK/bin/llvm-ar"
./build.sh
```

The script prepares `target/packages/wasi/wasm/` and
`target/packages/wasix/wasm/`. Enter the desired package directory for
the commands below. To build only portable WASI, run
`cargo build --locked --release --target wasm32-wasip1` instead and stay
in the source `wasm/` directory. Neither build requires a JavaScript
host or V8 download. [Third-party notices](../mcp-js-runtime/THIRD_PARTY_NOTICES.txt)
cover the embedded engine and compatibility code. The release ZIPs include
`THIRD_PARTY_NOTICES.txt` alongside this README.

## Run locally

Install the [Wasmer CLI](https://docs.wasmer.io/install). From `wasm/`,
try the same request that an MCP client would send.

```sh
module=target/wasm32-wasip1/release/mcp-js.wasm
if [ ! -f "$module" ]; then module=target/wasm32-wasip1/release/mcp-js-wasix.wasm; fi
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"const n: number = await Promise.resolve(21); console.log(n * 2)"}}}' | wasmer run "$module"
```

Parse the JSON in the first text block. Expect `"output":"42"` and a
unique `execution_id`. Script failures include an `error` field. The
example exits after printing the result, clearing its in-memory history.
To send multiple requests, run `wasmer run -e stdio .`. The default
package entrypoint serves HTTP.

An MCP client can launch the module directly. Only give trusted clients
access to this process. Stdio uses the permissions of the configured host
and does not require a bearer token.

```json
{
  "mcpServers": {
    "js": {
      "command": "wasmer",
      "args": ["run", "/absolute/path/to/mcp-js.wasm"]
    }
  }
}
```

## Deploy to Wasmer Edge

1. Run `wasmer package build --check .` to validate the module and manifest.
2. Run `wasmer login`, then `wasmer deploy`. Choose a namespace, a new app
   name and the local package. The CLI writes `app.yaml` for subsequent
   deployments. See the [WCGI guide](https://docs.wasmer.io/edge/guides/wcgi-on-edge).
3. Generate a random token with `openssl rand -hex 32`. Set the
   [app secret](https://docs.wasmer.io/edge/learn/secrets) `MCP_JS_TOKEN`
   and redeploy. Alternatively configure JWT verification below. Keep
   secrets out of the package, guest modules and source control.
4. Configure a non-browser Streamable HTTP client with the HTTPS URL
   ending in `/mcp` and `Authorization: Bearer <token>`. Anyone authorized
   to execute scripts can consume app resources and access the capabilities
   you grant.

Set `APP_URL` to the HTTPS origin and `MCP_JS_TOKEN` to your token in a local
shell to check the deployed routes.

```sh
curl -fsS "$APP_URL/health"
curl -fsS "$APP_URL/mcp" \
  -H "Authorization: Bearer $MCP_JS_TOKEN" \
  -H 'Accept: application/json, text/event-stream' \
  -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"console.log(6 * 7)"}}}'
curl -fsS "$APP_URL/api/exec" \
  -H "Authorization: Bearer $MCP_JS_TOKEN" \
  -H 'Content-Type: application/json' \
  --data '{"code":"console.log(42); artifact(\"result\", \"text/plain\", \"done\")"}'
```

If the Edge app runs in proxy mode instead of WCGI (no CGI environment,
stdin held open), set `MCP_JS_HTTP=1` (or pass `--http`): the WASIX build
binds `PORT` (default 8080) with WASIX sockets and serves the same routes
as a long-lived HTTP server, one request per connection. This is how
`mcp-js-codex.wasmer.app` runs; a WCGI-only build deadlocks there because
absent `CONTENT_LENGTH` previously meant reading stdin to EOF.

`GET /` and `GET /health` are public. The other endpoints require bearer
authentication, reject browser `Origin` headers and return 503 for missing
auth configuration. All POST routes require JSON. WCGI processes one
request per instance. MCP notifications receive an empty 202 response.
There is no SSE stream or session ID.

By default REST waits for the script to finish and returns `output` and any
`error` or `artifacts`. The body accepts the same arguments as `run_js`,
including `code`, `heap_memory_max_mb` and `execution_timeout_secs`.
Malformed inputs receive HTTP 400. Check for a script `error` even on
200. To receive an
`execution_id` over HTTP, [enable volume history](#execution-history).

### Local HTTP test

Wasmer 7.6 runs WCGI on Edge only. Wasmer 7.1.0 still has a local WCGI
runner. To test on loopback, use a disposable token and private directories.

```sh
export MCP_JS_TOKEN="$(openssl rand -hex 32)"
export APP_URL=http://127.0.0.1:18998
history_dir=$(mktemp -d)
artifact_dir=$(mktemp -d)
wasmer run --addr 127.0.0.1:18998 --env "MCP_JS_TOKEN=$MCP_JS_TOKEN" \
  --env MCP_JS_EXECUTIONS=volume --volume "$history_dir:/executions" \
  --env MCP_JS_ARTIFACTS=volume --volume "$artifact_dir:/artifacts" . &
runner=$!
```

In the same shell try the curl commands above and the [execution](#execution-history)
and [artifact](#artifacts) lookups below. Add `-H 'Connection: close'` to each
local command if the older runner stalls between requests. Stop the
runner with `kill "$runner"` and clear the disposable variables with
`unset MCP_JS_TOKEN APP_URL`.

### Authentication and local JWKS

Shared tokens must be at least 32 bytes. To verify signed JWTs instead,
configure all three settings below. Setting any one selects JWT mode and
disables shared-token authentication, including on configuration errors.

| Setting | Value |
| --- | --- |
| `MCP_JS_JWKS` | Public JWKS JSON with RSA signing keys and unique, nonempty `kid` values. Up to 100 keys and 1 MiB before host environment limits. |
| `MCP_JS_ISSUER` | Exact issuer string. |
| `MCP_JS_AUDIENCE` | Required audience, matched against a string or an array. |

Pass a signed RS256 access token as the bearer value. The verifier checks
the signature by `kid`, issuer, audience, expiration and optional `nbf` with
no clock skew allowance. Deploy a new key set to rotate keys. The command
never fetches keys over the network.

## Execution history

By default, stdio retains the last 64 runs in memory for the life of the
process. Set `MCP_JS_EXECUTIONS=off` to disable history. With history
enabled, `run_js` and `POST /api/exec` include an `execution_id` in
the response. The ID lets you check progress or read a saved result
without rerunning code.

Use `list_executions` with `{}` to find an ID. Pass it as `execution_id`
to the other two MCP tools.

| Tool | Result |
|---|---|
| `list_executions` | An `executions` array of visible runs, newest first. Each entry has `execution_id`, `status`, `started_at` and `completed_at`. |
| `get_execution` | Current status, timestamps, error, artifact metadata and any saved `heap` ID. |
| `get_execution_output` | Captured console text in `data`, line and byte offsets, totals and `has_more`. |

Start with `line_offset: 1` and `line_limit: 100`, the defaults. Both
must be positive integers. While `has_more` is true, pass `next_line_offset`
as `line_offset`. Supplying `byte_offset` selects byte mode, starting
at 0. Use a positive `byte_limit` (default 4,096) and resume with
`next_byte_offset`. Byte mode retains the final console newline that
line mode and inline output drop.

WCGI disables history by default. To look up runs across HTTP requests
on Edge, merge these settings into `app.yaml` and redeploy.

```yaml
env:
  MCP_JS_EXECUTIONS: volume
volumes:
  - name: executions
    mount: /executions
```

Use a dedicated writable directory for `/executions`. The volume has
64 slots shared across callers. Keep it separate from the guest's
`/data` mount. For local persistence on stdio, use
`wasmer run --env MCP_JS_EXECUTIONS=volume --volume "$PWD/history:/executions" -e stdio .`
after creating a private `history` directory.

With volume history, replace `UUID` with an ID from an HTTP execution
and use the same credentials to read the record and its console output.

```sh
curl -fsS "$APP_URL/api/executions" -H "Authorization: Bearer $MCP_JS_TOKEN"
execution_id=UUID
curl -fsS "$APP_URL/api/executions/$execution_id" \
  -H "Authorization: Bearer $MCP_JS_TOKEN"
curl -fsS "$APP_URL/api/executions/$execution_id/output?line_limit=10" \
  -H "Authorization: Bearer $MCP_JS_TOKEN"
```

JWT lookups require the original issuer and nonempty subject. For a
shared token or a JWT with no subject, use the same bearer token.
Stdio records are separate from HTTP records.
Missing, evicted and other callers' records return MCP `-32004` or
REST `404`. With a custom policy, grant each lookup separately.
If the script finished but saving history failed, check the effects of
any writes or downstream calls before retrying.

## Background jobs on WASIX

Run a gateway and a separate worker with a shared private `/executions`
mount. The host must support atomic file operations across processes.
Check this before deploying on Edge. From the WASIX package directory,
start a stdio gateway.

```sh
mkdir -m 700 executions
wasmer run --net --volume "$PWD/executions:/executions" \
  --env MCP_JS_EXECUTIONS=volume --env MCP_JS_JOBS=volume \
  target/wasm32-wasip1/release/mcp-js-wasix.wasm
```

In another terminal in the same directory, start a worker. Use
`--worker-once` to take at most one queued job and exit.

```sh
wasmer run --net --volume "$PWD/executions:/executions" \
  --env MCP_JS_EXECUTIONS=volume --env MCP_JS_JOBS=volume \
  target/wasm32-wasip1/release/mcp-js-wasix.wasm -- --worker
```

Use the same settings, policy and mounts on both processes, including
`/data` and `/artifacts` if configured. HTTP gateways use the same two
volume settings. Only queued jobs retain submitted code and verified
claims on the volume. The worker rechecks policy and JWT expiry.
Active jobs keep their slots until they finish.

Pass `{"code":"console.log(42)","wait":false}` to `run_js` or
`POST /api/exec`. Expect `{"execution_id":"<uuid>","status":"queued"}`
(HTTP 202 for REST). Omitting `wait` or setting it to `true` keeps the
call synchronous. Use `get_execution` to poll and `get_execution_output`
to read partial logs. Jobs can be `queued`, `running` or `cancelling`,
then `completed`, `failed`, `timed_out` or `cancelled`.

To stop a job, pass `{"execution_id":"<uuid>"}` to `cancel_execution`
or send `{}` to `POST /api/executions/{id}/cancel` as the same caller.
Grant `cancel_execution` in a custom policy. After `{"ok":true}`, poll
for the final status. Cancellation is cooperative and cannot undo
dispatched operations. Workers never replay a dispatched job.

After a crash, stop all workers and gateways sharing the volume.
Use the worker command with `--recover-jobs` in place of `--worker`.
It marks all running jobs failed, completes cancellations and leaves
queued jobs and partial logs intact. Check side effects before retrying.
Inspect any remaining stale `.pending` files with all writers stopped.

## Heap snapshots on WASIX

With history enabled, pass `{"code":"globalThis.counter = 41","snapshot":true}`
to `run_js`. Copy the `heap` value from the reply or `get_execution`.
Replace `DIGEST` in `{"code":"console.log(++globalThis.counter)","heap":"DIGEST"}`
and run it as the same caller. Expect `42` and a new `heap` digest.
Each restore starts an independent branch and saves on success.
Custom policies must grant `save_heap` to save and both `restore_heap`
and `save_heap` to continue.

Snapshots live with their execution records in stdio memory or on
`/executions`. QuickJS saves data reachable from new `globalThis`
properties, including aliases, cycles, `Date`, `BigInt`, `Map`, `Set` and
typed arrays. Module locals and stacks expire. Closures, native bindings
and accessors fail the save. Snapshots are limited to 256 KiB encoded
and 4,096 graph nodes.
Restoring never replays the original script.

## Initialization and pre-run scripts

Use `MCP_JS_INIT_SCRIPT` to define helpers and `MCP_JS_PRE_RUN_SCRIPT`
to prepare values before the submitted code. Both settings accept
inline JS or TS modules of up to 256 KiB each. File references such
as `@file` are unsupported. For example, the following returns `42`.

```sh
wasmer run \
  --env 'MCP_JS_INIT_SCRIPT=globalThis.twice = (x: number) => 2 * x' \
  --env 'MCP_JS_PRE_RUN_SCRIPT=globalThis.answer = twice(21)' -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"console.log(answer)"}}}
RPC
```

Each `run_js` or `POST /api/exec` repeats both steps by default. Restoring
a snapshot skips initialization and still runs the pre-run script.
Use `globalThis` to share values across modules.
Keep secrets out of scripts and globals. All three modules share policy,
the execution deadline, heap and output budgets. A setup failure stops
the run. Direct MCP forwarding and lookups skip the scripts.

## Guest APIs

Use `console.log` for output. Top-level await, promises, timers,
`structuredClone`, text encoders and decoders, `atob`, `btoa`, URL APIs,
Web Streams, `Headers`, `Request`, `Response`, `Blob`, `File` and `FormData`
are available. Outbound `fetch` requires the WASIX build and a host grant.

`URLPattern` supports component and string patterns with `test` and
`exec`. Normalized JSON input plus the base URL is limited to 8,192
bytes per operation. Web Crypto includes `crypto.randomUUID()`,
`crypto.getRandomValues` for integer typed arrays up to 65,536 bytes
and `crypto.subtle` for SHA-1, SHA-256, SHA-384 and SHA-512 digests
and HMAC. Randomness requires an `entropy` grant with a custom policy.

### Bundled modules

Static and dynamic imports use exact registered names. The compatibility
modules provide subsets of these Node APIs.

- `node:assert`, `node:assert/strict`, `node:buffer`, `node:console`,
  `node:diagnostics_channel`, `node:events`, `node:path`, `node:perf_hooks`
- `node:querystring`, `node:stream`, `node:stream/web`, `node:timers`,
  `node:timers/promises`, `node:url`, `node:util`, `node:util/types`
- `node:process` is virtual with an empty environment and `/` as its cwd.
- `node:fs` and `node:fs/promises` require file access below.
- `node:crypto` provides hashing, HMAC, random bytes, UUIDs,
  `timingSafeEqual` and Web Crypto. `node:os` describes the WASI guest.
- `node:path/posix`, `node:path/win32`, `node:string_decoder` and
  `node:stream/consumers` support path and data processing.
- `node:module` provides `builtinModules` and `isBuiltin`. There is no
  `require` loader.

Set `MCP_JS_MODULES` to a JSON object mapping import names to JavaScript ESM
source, up to 256 KiB total. Use plain JavaScript for these modules.
The `node:` prefix and `init.js`, `pre_run.js` and `run_js.js` are
reserved. Registered names take priority over remote resolution.
Treat module contents as visible to guests.

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"import { twice } from \"math\"; console.log(twice(21))"}}}' |
  wasmer run --env 'MCP_JS_MODULES={"math":"export const twice = n => n * 2"}' "$module"
```

### Fetch and remote imports on WASIX

Both are disabled unless the operator grants an **exact origin**. An origin
includes the scheme, host and port, e.g. `https://api.example.org`. Set
`MCP_JS_FETCH` and `MCP_JS_IMPORTS` independently to comma-separated origins.
Paths, credentials and wildcards are invalid. Use trusted HTTPS origins.
Plain HTTP is available for local development. The policy and origin checks
also apply to relative dependencies and dynamic imports.

For example, run the network package with a Wasmer DNS grant and an
application grant. From the WASIX package directory run

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"const r = await fetch(\"https://example.com/\"); console.log(r.status)"}}}' |
  wasmer run --net=dns:allow=example.com:443 --env MCP_JS_FETCH=https://example.com -e stdio .
```

The host must allow outbound WASIX sockets and DNS. Use the narrowest
network grant available. For Wasmer Edge, deploy the WASIX package and
merge the desired settings into `app.yaml`. Confirm the deployed app's
egress permissions and test with your own origins. The local WCGI runner
also needs `--net` or a matching network filter.

```yaml
env:
  MCP_JS_FETCH: "https://api.example.org"
  MCP_JS_IMPORTS: "https://cdn.example.org"
```

```js
import { summarize } from "https://cdn.example.org/report.js";
const response = await fetch("https://api.example.org/data");
if (!response.ok) throw new Error(String(response.status));
console.log(summarize(await response.json()));
```

- `fetch` supports GET, HEAD, POST, PUT, PATCH, DELETE and OPTIONS. The
  host buffers responses, requests identity encoding and controls framing
  headers. Redirects reject unless `redirect: "manual"` is set, in which
  case the original redirect response is returned. The host never follows
  a redirect. It adds no credentials, cookies or proxy settings.
- Imports require UTF-8 ESM with a 2xx response. Remote modules can resolve
  assets with `new URL("./data.json", import.meta.url)`. Fetching those
  assets still requires `MCP_JS_FETCH`. Files ending in `.ts` or `.mts`
  go through SWC. `npm:pkg@version` and `jsr:@scope/pkg@version`
  resolve through `https://esm.sh/` and `https://esm.sh/jsr/` respectively.
  This requires explicitly allowing `https://esm.sh`. Prefer pinned URLs
  that serve ESM directly. Packages requiring a redirect, native addons or
  unsupported built-ins will fail. Code runs with the caller's permissions.
- For a private HTTPS server you can supply one additional trusted PEM CA
  certificate as `MCP_JS_CA_CERT`. The client uses rustls with public WebPKI
  roots and checks the certificate and server name.
- A run has a shared budget of 16 network exchanges, 256 KiB per upload and
  1 MiB per response. Request headers are limited to 16 KiB of serialized
  pairs and response headers to 32 KiB. Each HTTP/1.1 exchange blocks the
  guest. Sending `FormData` requires an `entropy` grant for 12 bytes from
  `getRandomValues` when a policy is set. An abort signal can stop
  dispatch before the host call. Socket
  operations use the remaining execution deadline. WASIX DNS has no timeout
  argument, so configure a host deadline as well.

### Managed MCP tools and forwarding on WASIX

Use the WASIX package to call tools on one or more Streamable HTTP servers.
There are two ways to call the same downstream tool.

- In `run_js` or `/api/exec`, use `mcp.servers`, `mcp.listTools("east")`
  and `await mcp.callTool("east", "search", args)`. The first two return
  arrays synchronously. Omit the server name to list all sources when
  the policy allows that operation.
- An MCP client can discover `east__search` alongside `run_js` and invoke
  it directly with the downstream input schema. This path requires an
  additional proxy grant. No guest JavaScript runs on a direct call.

Set `MCP_JS_SERVERS` to a JSON array of HTTP sources. Use a unique alias
matching `[a-z][a-z0-9-]*` and the full endpoint URL. For production,
use HTTPS and store the entire setting as a Wasmer secret if it contains
a `bearer_token` or an `oauth` client secret. Omit credentials for a
public endpoint. The host sends that credential only to its configured
endpoint. It never copies incoming authorization, session headers or
request metadata to the downstream server.
Use trusted servers because they control the content of their tool results.

```json
[
  {"name":"east","transport":"http","url":"https://east.example/mcp"}
]
```

Instead of a static `bearer_token`, a source can use OAuth
client-credentials against an OpenID Connect issuer such as a Keycloak
realm. The host discovers the token endpoint from
`{issuer}/.well-known/openid-configuration`, obtains an access token
with the configured client, caches it for the current invocation only
(WASIX sessions do not outlive one invocation), and injects it as the
downstream `Authorization: Bearer` header. The client secret and access
token never reach guest code, policy inputs, errors or logs. On a
downstream `401` the host refreshes the token once and retries only
requests that cannot have dispatched side effects (`initialize`,
`tools/list`); a dispatched `tools/call` is never replayed. Token
endpoint failures fail closed. `bearer_token` and `oauth` are mutually
exclusive. The issuer, token endpoint and downstream MCP server all
require HTTPS outside loopback. Discovery and token requests count
against the same per-invocation network budget as downstream MCP requests.

For example, calling a weechat-mcp bridge on Railway that validates
JWTs from a Keycloak `codex` realm, with mcp-js deployed on Wasmer Edge:

```json
[
  {
    "name": "weechat",
    "transport": "http",
    "url": "https://weechat-mcp.example.up.railway.app/mcp",
    "oauth": {
      "issuer": "https://keycloak-production-295b.up.railway.app/realms/codex",
      "client_id": "mcp-js-service",
      "client_secret": "<from a Wasmer secret, never committed>"
    }
  }
]
```

Optional `scope` and `resource` fields are sent with the grant when the
authorization server requires them. Interactive OAuth flows
(authorization code, device flow, dynamic registration) remain future
work tracked in
[#491](https://github.com/r33drichards/mcp-js/issues/491); use native
hosting for those.

Set `MCP_JS_POLICY` to a Rego policy granting the desired operations.
[managed.rego](managed.rego) grants both call paths for `east`'s `search`
tool. Remove its `mcp_proxy` rules for guest-only calls. Adjust the
server, tool and argument checks for your deployment. These grants are
independent of `MCP_JS_FETCH` and `MCP_JS_IMPORTS`. The Wasmer host still
needs network permission for the destination.

For example, after setting `MCP_JS_SERVERS` in the shell and replacing
the example domain with your own, run this from the extracted WASIX
package's `wasm/` directory. Use a public test endpoint for this example
because command-line arguments may be visible to other local users.

```sh
wasmer run --net=dns:allow=east.example:443 \
  --env "MCP_JS_SERVERS=$MCP_JS_SERVERS" \
  --env "MCP_JS_POLICY=$(cat managed.rego)" -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/list"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"east__search","arguments":{"q":"Wasmer"}}}
RPC
```

The equivalent guest call uses the original names.

```js
console.log(mcp.servers);
console.log(mcp.listTools("east").map(t => t.name));
const answer = await mcp.callTool("east", "search", { q: "Wasmer" });
console.log(answer.content);
```

A downstream `isError: true` result throws `McpToolError` in JavaScript.
Inspect `error.serverName`, `error.toolName` and `error.result`. Direct
calls return the error result to the MCP client. Both paths check the
input and structured output schemas locally. They omit ambiguous names,
app-only tools, private metadata and resource blocks. Qualified names
are limited to 128 characters. The `runjs__` stub prefix is reserved.

The host connects on first use and handles initialization, paginated
discovery, protocol and session headers, and best-effort session deletion.
It reuses the catalog and session within one request only. Each new
`run_js`, direct call or discovery request starts fresh. A lost reply
can leave the outcome unknown. The host never retries a tool call.

- Configure at most 16 sources in 64 KiB. Each catalog is limited to 256
  tools and 1 MiB across pages. The combined listing is limited to 1 MiB.
- The 16-exchange budget includes initialization, notifications, pages,
  calls, cleanup, guest fetches, imports and OAuth discovery/token
  requests. A first call to a one-page server takes four exchanges before
  cleanup (six with OAuth discovery and token fetch). Use targeted
  discovery for large deployments. Direct listings skip unavailable sources.
- Direct requests have a 30-second deadline. Guest calls use the script
  deadline. Network exchanges block the guest. Configure a host timeout too.
- JSON and finite SSE replies to HTTP POSTs are supported. Use the native
  server for interactive options, interactive OAuth flows, long-lived
  streams, subscriptions, instructional stubs, resource proxying and
  subprocess transports.

### Artifacts

Call `artifact(key, mime, data)` with a string, ArrayBuffer or view. Reusing
a key replaces its previous value. Up to 16 keys and 256 KiB of raw data
can be returned per call. Keys are limited to 256 bytes and MIME types to
128 bytes.

```js
import { Buffer } from "node:buffer";
artifact("table", "text/csv", "name,value\nanswer,42\n");
artifact("bytes", "application/octet-stream", Buffer.from([0, 255]));
```

MCP returns an `artifacts` metadata array in the first text block and one
content block per artifact in order. Images and audio use the matching MCP
types. Other payloads use UTF-8 or Base64 text as indicated by `encoding`.
REST includes `data` directly in each metadata entry.

Artifact storage is independent of history. Stdio retains artifacts
in memory until the process exits. WCGI disables storage by default.
Set `MCP_JS_ARTIFACTS=off` to keep only inline responses, or
`MCP_JS_ARTIFACTS=volume` to retain artifacts across requests and restarts.
On Edge, merge these settings into `app.yaml` and redeploy.

```yaml
env:
  MCP_JS_ARTIFACTS: volume
volumes:
  - name: artifacts
    mount: /artifacts
```

Keep the writable `/artifacts` directory separate from `/data` and
`/executions`. The store supports 128 keys per process or volume, up to
256 KiB each. A full store accepts replacements only. Reusing a key
replaces its contents for that caller. Stored writes survive a later
script failure or history eviction. An abrupt host shutdown can leave `.pending` files on
either storage volume. Stop all writers before removing stale files
with that suffix.

Use the same caller identity as for [execution history](#execution-history).
After the HTTP example above, list metadata and download the `result`
artifact. Expect `done` from the second request.

```sh
curl -fsS "$APP_URL/api/artifacts" -H "Authorization: Bearer $MCP_JS_TOKEN"
curl -fsS "$APP_URL/api/artifacts/result" -H "Authorization: Bearer $MCP_JS_TOKEN"
```

The listing contains an `artifacts` array sorted by key, with `key`,
`mime_type`, `size_bytes`, `created_at` and, when known, `execution_id`.
REST downloads return raw bytes. When storage is enabled, the following
interfaces also read the caller's data.

- MCP `list_artifacts` takes `{}` and returns the same listing as REST.
  `get_artifact` takes `{"key":"result"}`. The first text block contains
  metadata and `encoding`. The second block contains the payload as
  `image` or `audio` (Base64 media), `utf-8` or `base64` (text).
- JavaScript `artifact.list()` returns the metadata array. `artifact.get(key)`
  returns metadata with `bytes` as a `Uint8Array`, or `null` if missing.
  Each run allows 128 guest artifact operations including writes.

### Files and persistence

File access is **off by default**. Set `MCP_JS_FS` to `memory` for isolated
scratch files per call, `read` for a read-only mount or `readwrite` for a
writable mount. Mount only a dedicated directory as `/data`. Use clean
absolute paths under it. Do not share a directory containing secrets, hard
links, devices or nested mounts.

```sh
mkdir -p ./data/public
echo 'hello' > ./data/public/greeting.txt
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"console.log(await fs.readFile(\"/data/public/greeting.txt\", \"utf8\"))"}}}' |
  wasmer run --env MCP_JS_FS=read --env "MCP_JS_POLICY=$(cat example.rego)" \
    --volume "$PWD/data:/data" "$module"
```

`fs` and `fs.promises` expose `readFile`, `writeFile`, `mkdir`, `stat` and
`readdir`. `fs` also exposes their `Sync` variants. `node:fs` exports the
sync functions and `promises`. `node:fs/promises` exports the async functions.

```js
import { readFile, writeFile } from "node:fs/promises";
await writeFile("/data/report.txt", "answer 42");
console.log(await readFile("/data/report.txt", "utf8"));
```

Reads return `Uint8Array` by default. Writes take strings or `Uint8Array`.
Limits per call are 128 operations, 256 KiB per transfer, 1 MiB combined
read/write traffic and 256 names per directory listing. Set a storage quota
on the host for persistent data.

To use a [Wasmer volume](https://docs.wasmer.io/edge/learn/volumes), merge
these settings into `app.yaml` and redeploy. This example grants all
authorized callers read/write access unless you restrict it by policy.

```yaml
env:
  MCP_JS_FS: readwrite
volumes:
  - name: data
    mount: /data
```

The mount is shared across requests and users. Concurrent updates are
possible. Use separate deployments or restrict access with a policy before
sharing it between users. Renaming or removing a volume deletes its data
when redeployed.

### Local policy

Set `MCP_JS_POLICY` to trusted Rego v1 source, such as [example.rego](example.rego).
The entrypoint is `data.mcp.wasi.allow`. With no policy, only the configured non-MCP guest capabilities are available.
Managed MCP calls always require explicit grants. With a policy, only a boolean `true` permits
an action. A policy cannot enable a capability that the host has disabled.

| `input.capability` | Other input fields |
| --- | --- |
| `run_js` | `code_bytes` before compilation |
| `list_executions` | No extra fields. Only entries with `get_execution` approval are returned. |
| `get_execution`, `get_execution_output` | `execution_id` requested by the caller |
| `module` | `specifier` for each import, including dependencies. Remote imports also include `referrer`, `specifier_type`, `url`, `url_parsed` and `method`. |
| `fetch` | `method`, `url`, `url_parsed` and `data_length` |
| `filesystem` | `operation` and absolute `path` |
| `mcp_tools` | `operation` is `list_servers`, `list_tools` (with `server_name`, empty for all), or `mcp_call_tool` (with `server`, original `tool` and `arguments`). Both call paths require the last grant. |
| `mcp_proxy` | `surface` is `mcp`. Both `method` and `operation` are `tools/list` or `tools/call`. Includes `server`, `caller.transport` (`stdio` or `http`), verified `caller.issuer` and `caller.subject` if present. Listing checks each source, then each original `name`. Calling checks the original `name` and `arguments`. |
| `artifact` | `operation` is `write` (with `key`, `mime` and `data_length`), `list`, `meta` or `read` (both with `key`). Listing needs `list`. Both `list_artifacts` and `get_execution` filter metadata by `meta`. Retrieval needs `meta` and `read`. |
| `entropy` | `operation` is `getRandomValues` or `randomUUID`. `out_length` is the requested number of bytes, 16 for UUIDs. |

`url_parsed` includes `scheme`, `host`, `port`, `path` and `query`.
`input.claims` contains verified JWT claims or `{}` for stdio and shared
tokens. A denied execution returns MCP error `-32003` or HTTP 403 on REST.
A denied operation inside a script throws a JavaScript exception. Invalid
policies prevent execution. This entrypoint uses a different input model
from the native server's per-service policies.

## Limits and remaining features

- Each request and the captured console output are limited to 256 KiB each.
  The QuickJS heap defaults to 32 MiB and is clamped to 16–32 MiB.
- `execution_timeout_secs` accepts 1–300 seconds with a default and ceiling
  of 30 seconds. Checks are cooperative. The limits do not cover compilation,
  all engine operations, host callbacks or the whole Wasm instance. Configure
  host memory, time and request limits too.
- Use the native server for subprocesses, nested WebAssembly, V8 snapshots,
  artifact uploads and clustering. See
  [issue #491](https://github.com/r33drichards/mcp-js/issues/491).

## Verify a checkout

After `./build.sh`, install Wasmer 7.6, Python 3.11+ and the OpenSSL CLI.
From the source `wasm/` directory run
`python3 -m unittest discover -s tests -p '*.py' -v`. The suite exercises the
compiled module through stdio and WCGI variables, including signed JWTs,
policy decisions and persistence across separate Wasmer processes.
WASIX tests use local HTTP and HTTPS servers for fetch, imports and managed MCP. They are skipped
if the WASIX binary is absent.

On Linux, run `bash test-release.sh` to verify the release ZIPs with
`zip`, `unzip`, `sha256sum` and `jq`. It runs both extracted packages
under Wasmer without publishing anything.
