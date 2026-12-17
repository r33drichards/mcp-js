# Run mcp-js on WASI or Wasmer Edge

This build exposes the stateless MCP `run_js` tool. It uses QuickJS because
the native server's V8 and Deno Core dependencies have no WASI build. The
two targets share the SWC TypeScript transform, execution limit handling,
console and timer wrappers, several web APIs, and the vendored MCP SDK.

Both engines consume a `GuestProgram` containing source, memory budget and
timeout. They return the same `StatelessResult` payload. The native server
owns file authorization, scheduling and storage. The WASI command runs each
request directly and exposes no native host services to the guest.

## Get the module

If you downloaded the **mcp-js-wasi** artifact from the **Build WASI server**
workflow, extract it and enter the `wasm` directory. Keep the directory
structure intact so `wasmer.toml` can find the module. Skip the compilation
step.

To build from a checkout, start at the repo root. Use Rust with rustup, a
host C toolchain, curl and tar. The QuickJS build script downloads its own
WASI SDK unless `WASI_SDK` points at an installed SDK. CI pins Rust 1.100.1
and [WASI SDK 35](https://github.com/WebAssembly/wasi-sdk/releases/tag/wasi-sdk-35).

```sh
cd wasm
rustup target add wasm32-wasip1
cargo build --locked --release --target wasm32-wasip1
```

The result is a standalone WASI Preview 1 command at
`target/wasm32-wasip1/release/mcp-js.wasm`. It needs no JavaScript host,
V8 download, network permission or mounted directories.

## Try stdio

Install the [Wasmer CLI](https://docs.wasmer.io/install). Run these commands
from `wasm/`.

```sh
module=target/wasm32-wasip1/release/mcp-js.wasm
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"const n: number = await Promise.resolve(21); console.log(n * 2)"}}}' | wasmer run "$module"
```

The first text block in the reply contains `{"output":"42\n"}`. A script
exception adds an `error` field. An MCP client can launch the module directly
with an absolute path in its configuration.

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

The equivalent package command is `wasmer run -e stdio .`. The default
package entrypoint is for HTTP. Wasmer 7.6 supports that runner on Edge only.

For an optional local HTTP test, Wasmer 7.1.0 still includes the WCGI
runner. Use a disposable test token on loopback.

```sh
export MCP_JS_TOKEN="$(openssl rand -hex 32)"
export APP_URL=http://127.0.0.1:18999
wasmer run --addr 127.0.0.1:18999 --env "MCP_JS_TOKEN=$MCP_JS_TOKEN" .
```

Use the same variables in another terminal to run the checks below. The
older local runner can stall between separate curl invocations. Adding
`-H 'Connection: close'` to each local curl command resolved this in testing.

## Deploy to Wasmer Edge

1. Run `wasmer package build --check .` to validate the module and manifest.
2. Run `wasmer login`, then `wasmer deploy`. Choose your namespace and a new
   app name and select the local package. The CLI writes `app.yaml` for
   subsequent deployments. See the [WCGI deployment guide](https://docs.wasmer.io/edge/guides/wcgi-on-edge).
3. Generate a random token with `openssl rand -hex 32`. Store it as the
   [app secret](https://docs.wasmer.io/edge/learn/secrets) `MCP_JS_TOKEN`
   in Wasmer and redeploy. Keep it out of the package and source control.
   The server returns 503 on `POST /mcp` until the secret is at least 32 bytes.
4. Configure a non-browser Streamable HTTP client with your HTTPS URL ending in
   `/mcp` and an `Authorization: Bearer <token>` header. Only give this token
   to trusted clients. Anyone who has it can run code and consume app resources.

To check the deployment, set `APP_URL` to the HTTPS origin and `MCP_JS_TOKEN`
to the same secret in your local shell.

```sh
curl -fsS "$APP_URL/health"
curl -fsS "$APP_URL/mcp" \
  -H "Authorization: Bearer $MCP_JS_TOKEN" \
  -H 'Accept: application/json, text/event-stream' \
  -H 'Content-Type: application/json' \
  --data '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"console.log(6 * 7)"}}}'
```

`GET /` and `GET /health` are public liveness checks. The WCGI command reads
one JSON request from stdin and returns one JSON response or an empty 202
for notifications. Requests with an `Origin` header are rejected. There is
no SSE stream or session ID.

## Scope and limits

- Each call runs inline JavaScript or TypeScript in a fresh runtime. Use
  `console.log` for results. TypeScript support strips types without checking
  them. Top-level await, promises, timers and structured cloning are available.
- This build has a fixed set of capabilities. It allows console output and
  timers. It has no policy loader, remote imports, file or network access,
  subprocesses, Node.js, guest WebAssembly, snapshots, artifacts, background
  jobs, REST sidecar, JWKS or clustering. Use the native server for those.
- Each message and each call's captured output are limited to 256 KiB.
  The QuickJS heap defaults to 32 MiB and can be reduced to 16 MiB with
  `heap_memory_max_mb`. Heap requests are clamped to 16–32 MiB.
  `execution_timeout_secs` accepts 1–300 seconds with a default and ceiling
  of 30 seconds. The engine checks time cooperatively while JavaScript
  runs. These limits do not cover compilation,
  the entire Wasm instance, or all engine operations. Configure resource and
  request limits at the host as well.

## Verify a checkout

With Python 3 and the Wasmer CLI on PATH, run `python3 tests/smoke.py`
after building. This exercises the compiled module through stdio and through
WCGI request variables, including authentication and timeout recovery.
The GitHub Actions workflow builds and tests the same target without deploying it.
