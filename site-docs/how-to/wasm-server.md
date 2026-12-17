# Run the WebAssembly server locally or on Wasmer Edge

Choose **mcp-js-wasi** for local computation on a WASI Preview 1 host.
Choose **mcp-js-wasix** on Wasmer for [outbound HTTP and remote
imports](wasix-network.md) or [downstream MCP tools](wasix-mcp.md).
Both packages support stdio and WCGI. WCGI lets the host handle incoming
HTTP even when the module has no socket access.

## Download a package

Open [GitHub Releases](https://github.com/r33drichards/mcp-js/releases)
and choose a tag whose **Assets** include the ZIP and its matching
`.zip.sha256` file. Both are public downloads. If a release predates
the Wasm packages or you need an unreleased revision, [build from
source](#build-from-source) using a checkout that includes `wasm/build.sh`.

To download a specific version into an empty directory, replace
`vVERSION` with the full tag, including the leading `v` and any
prerelease suffix such as `-rc.1`. Set `archive=mcp-js-wasix.zip`
for the network-enabled build.

```sh
tag=vVERSION
archive=mcp-js-wasi.zip
base="https://github.com/r33drichards/mcp-js/releases/download/$tag"
curl -fsSLO "$base/$archive" &&
  curl -fsSLO "$base/$archive.sha256"
```

Verify the download with `sha256sum -c "$archive.sha256"` on Linux
or `shasum -a 256 -c "$archive.sha256"` on macOS. Continue only when
the check reports `OK`.

```sh
unzip "$archive" && cd wasm
```

With the [Wasmer CLI](https://docs.wasmer.io/install) on your path,
[check the package](#check-the-package) before use.

## Build from source

Use a checkout of the repository, Rust via rustup, a host C compiler and
[WASI SDK 35](https://github.com/WebAssembly/wasi-sdk/releases/tag/wasi-sdk-35).
CI uses Rust 1.100.1. From the repository root, substitute the directory
where you extracted the SDK.

```sh
cd wasm
rustup target add wasm32-wasip1
export WASI_SDK=/absolute/path/to/wasi-sdk
export CC_wasm32_wasip1="$WASI_SDK/bin/clang"
export AR_wasm32_wasip1="$WASI_SDK/bin/llvm-ar"
./build.sh
```

Enter `target/packages/wasi/wasm/` or `target/packages/wasix/wasm/`.
Each directory contains its own binary, `wasmer.toml` and example policies.
Run the remaining commands from the package directory.

## Check the package

Validate the manifest and run a single TypeScript request over stdio.

```sh
wasmer package build --check .
wasmer run -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"const n: number = 21; console.log(n * 2)"}}}
RPC
```

Decode `result.content[0].text` as JSON. Expect `{"output":"42"}`.
An `error` field here means the script failed, even if the MCP
request succeeded.

## Connect a local MCP client

Give a trusted client the absolute path to the **directory containing
`wasmer.toml`**. Keep `-e stdio` because the package defaults to HTTP.

```json
{
  "mcpServers": {
    "js": {
      "command": "wasmer",
      "args": ["run", "-e", "stdio", "/absolute/path/to/wasm"]
    }
  }
}
```

Stdio trusts the launching client. Anyone who can write to that process
can use its configured capabilities. To run a binary directly on a WASI
host, use the [binary for your target](../reference/wasm-server.md#packages-and-commands).

## Read a file and return an artifact

For a read-only example, create a dedicated temporary directory and mount
it at `/data`. The packaged `example.rego` allows small scripts,
`readFile` under `/data/public/` and text artifacts.

```sh
data=$(mktemp -d)
mkdir "$data/public"
printf 'hello' > "$data/public/greeting.txt"
wasmer run --env MCP_JS_FS=read \
  --env "MCP_JS_POLICY=$(cat example.rego)" --volume "$data:/data" -e stdio . <<'RPC'
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"run_js","arguments":{"code":"const greeting = await fs.readFile('/data/public/greeting.txt', 'utf8'); artifact('greeting', 'text/plain', greeting)"}}}
RPC
```

Look for `greeting` in the first block's artifact metadata and `hello`
in the next block. Save the content on the client to keep it.

For temporary files without a mount, use `MCP_JS_FS=memory` and grant
the required operations in your policy. To persist files on Edge, mount
a [volume](https://docs.wasmer.io/edge/learn/volumes) at `/data` and
set `MCP_JS_FS` to `read` or `readwrite`. Mounted files are shared across
callers. Grant access only to a dedicated directory, exclude secrets
and links to other files, and set a storage quota.

## Deploy to Wasmer Edge

1. Set memory and wall-clock limits for the whole instance on the host.
   Review [execution limits](../reference/wasm-server.md#limits) and
   decide which callers should have permission to run code.
2. From the package directory, run `wasmer login` and `wasmer deploy`.
   Choose the namespace, a new app name and the local package. The CLI
   writes `app.yaml` for future deployments. The default `serve` command
   uses [WCGI](https://docs.wasmer.io/edge/guides/wcgi-on-edge).
3. Generate a token with `openssl rand -hex 32`. Save the value securely
   and set it as the [app secret](https://docs.wasmer.io/edge/learn/secrets)
   `MCP_JS_TOKEN`. Keep it out of the package and source control.
   Redeploy the app. Without valid authentication settings, execution
   returns HTTP 503 even if the public health check succeeds.
4. For per-user policy decisions, configure [local JWT verification](../reference/wasm-server.md#environment-variables)
   in place of a shared token. Set all three JWT variables together.
   Setting any one disables shared-token authentication.
5. To use WASIX networking, confirm the host permits outbound connections
   to the selected destinations. Configure the required [origins](wasix-network.md)
   or [MCP servers and policy](wasix-mcp.md) and redeploy.

## Verify HTTP access

Set `APP_URL` to the application's HTTPS origin without a trailing slash.
Set `MCP_JS_TOKEN` locally to the shared token or a valid signed JWT.
Use a non-browser client. Both POST routes reject requests with an `Origin`
header.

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
  --data '{"code":"console.log(6 * 7)"}'
```

Check for `"status":"ok"` on the public route. The MCP reply wraps
`{"output":"42"}` in its first text block. REST returns that object
directly. Point your Streamable HTTP client at `$APP_URL/mcp` and
configure the same bearer header. See [error codes](../reference/wasm-server.md#errors)
if either request fails.

### Test WCGI on loopback

Wasmer 7.6 runs WCGI on Edge. To exercise the HTTP routes locally with
Wasmer 7.1.0, use a disposable token and start the local WCGI runner.

```sh
export MCP_JS_TOKEN="$(openssl rand -hex 32)"
export APP_URL=http://127.0.0.1:18998
wasmer run --addr 127.0.0.1:18998 --env "MCP_JS_TOKEN=$MCP_JS_TOKEN" . &
runner=$!
```

Once the runner is listening, run the [HTTP checks](#verify-http-access)
in the same shell. Add `-H 'Connection: close'` to each local curl
command if the older runner stalls between requests. Stop the runner
with `kill "$runner"` and clear the disposable values with
`unset MCP_JS_TOKEN APP_URL`.
