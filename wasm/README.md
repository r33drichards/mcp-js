# Run mcp-js on WASI or Wasmer Edge

Run JavaScript and TypeScript through MCP over stdio, authenticated HTTP
(`POST /mcp`), or synchronous REST (`POST /api/exec`). Each `run_js` call
starts a fresh QuickJS context. Files persist only when you opt into a
mounted directory. The native V8 and WASI builds share program preparation,
SWC type stripping, execution limits, console and timer wrappers, and the
stateless result format.

## Get the module

Choose an artifact from **Build WASI server**.

| Package | Host | Network |
| --- | --- | --- |
| **mcp-js-wasi** | Standard WASI Preview 1 | No sockets |
| **mcp-js-wasix** | Wasmer with WASIX sockets | Opt-in [fetch and remote imports](#fetch-and-remote-imports-on-wasix) |

Extract the ZIP and enter `wasm/`. Each package has its own `wasmer.toml`
and binary. You can skip compilation.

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
host or V8 download. [Third-party notices](THIRD_PARTY_NOTICES.txt) cover
the embedded engine and compatibility code.

## Run locally

Install the [Wasmer CLI](https://docs.wasmer.io/install). From `wasm/`,
try the same request that an MCP client would send.

```sh
module=target/wasm32-wasip1/release/mcp-js.wasm
if [ ! -f "$module" ]; then module=target/wasm32-wasip1/release/mcp-js-wasix.wasm; fi
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"const n: number = await Promise.resolve(21); console.log(n * 2)"}}}' | wasmer run "$module"
```

The first text block contains `{"output":"42"}`. Script failures include
an `error` field. You can also run `wasmer run -e stdio .`. The default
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

`GET /` and `GET /health` are public. Both execution endpoints require
JSON, reject browser `Origin` headers and return 503 for missing auth
configuration. WCGI processes one request per instance. MCP notifications
receive an empty 202 response. There is no SSE stream or session ID.

**REST returns the result immediately** as `{output, error?, artifacts?}`.
The body accepts the same `code`, `heap_memory_max_mb` and
`execution_timeout_secs` fields as `run_js`. No execution ID is issued.
Malformed inputs receive HTTP 400. Check for a script `error` even on 200.

### Local HTTP test

Wasmer 7.6 runs WCGI on Edge only. Wasmer 7.1.0 still has a local WCGI
runner. To test on loopback, use a disposable token and start it from `wasm/`.

```sh
export MCP_JS_TOKEN="$(openssl rand -hex 32)"
export APP_URL=http://127.0.0.1:18999
wasmer run --addr 127.0.0.1:18999 --env "MCP_JS_TOKEN=$MCP_JS_TOKEN" .
```

Use the same variables in another terminal and try the curl commands above.
The older runner can stall between separate curl invocations. Adding
`-H 'Connection: close'` to each local command resolved this in testing.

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

## Guest APIs

Use `console.log` for output. Top-level await, promises, timers,
`structuredClone`, text encoders and decoders, `atob`, `btoa`, URL APIs,
Web Streams, `Headers`, `Request`, `Response`, `Blob`, `File` and `FormData`
are available. Outbound `fetch` requires the WASIX build and a host grant.

### Bundled modules

Static and dynamic imports use exact registered names. The compatibility
modules provide subsets of these Node APIs.

- `node:assert`, `node:assert/strict`, `node:buffer`, `node:console`,
  `node:diagnostics_channel`, `node:events`, `node:path`, `node:perf_hooks`
- `node:querystring`, `node:stream`, `node:stream/web`, `node:timers`,
  `node:timers/promises`, `node:url`, `node:util`, `node:util/types`
- `node:process` is virtual with an empty environment and `/` as its cwd.
- `node:fs` and `node:fs/promises` require file access below.

Set `MCP_JS_MODULES` to a JSON object mapping import names to JavaScript ESM
source, up to 256 KiB total. Use plain JavaScript for modules. TypeScript
stripping applies to the entry script. The `node:` prefix and `run_js.js`
are reserved. Registered names take priority over remote resolution.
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
  guest. An abort signal can stop dispatch before the host call. Socket
  operations use the remaining execution deadline. WASIX DNS has no timeout
  argument, so configure a host deadline as well.

### Calling another MCP server

WASIX scripts can POST JSON-RPC to an allowed HTTP MCP endpoint with `fetch`.
For a server returning JSON, send `initialize`, `notifications/initialized`,
`tools/list` and `tools/call`. Handle any negotiated version, authentication
and session headers in the client. Never put host secrets in guest source.
This works for stateless HTTP servers with JSON responses. Use the native
server for automatic discovery, `mcp.callTool`, managed credentials, SSE,
stdio subprocesses and proxy sessions.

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
REST includes `data` directly in each metadata entry. Clients must save
results they want to keep. To retain files across calls use a mounted volume.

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
The entrypoint is `data.mcp.wasi.allow`. With no policy, host settings
determine available operations. With a policy, only a boolean `true` permits
an action. A policy cannot enable a capability that the host has disabled.

| `input.capability` | Other input fields |
| --- | --- |
| `run_js` | `code_bytes` before compilation |
| `module` | `specifier` for each import, including dependencies. Remote imports also include `referrer`, `specifier_type`, `url`, `url_parsed` and `method`. |
| `fetch` | `method`, `url`, `url_parsed` and `data_length` |
| `filesystem` | `operation` and absolute `path` |
| `artifact` | `operation` (`write`), `key`, `mime` and `data_length` |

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
- Use the native server for managed downstream MCP connections, subprocesses,
  nested WebAssembly, V8 snapshots,
  durable artifact APIs, background jobs and clustering. See
  [issue #491](https://github.com/r33drichards/mcp-js/issues/491).

## Verify a checkout

After `./build.sh`, install Wasmer 7.6, Python 3.11+ and the OpenSSL CLI.
From the source `wasm/` directory run
`python3 -m unittest discover -s tests -p '*.py' -v`. The suite exercises the
compiled module through stdio and WCGI variables, including signed JWTs,
policy decisions and persistence across separate Wasmer processes.
WASIX tests run against local HTTP and HTTPS servers. They are skipped
if the WASIX binary is absent.
